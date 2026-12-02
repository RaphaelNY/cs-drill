//! M4 套卷：把题库 `question.sources` 聚合成 `exam_paper`，并提供卷列表、套卷答题
//! （计时 / 逐题 / 交卷报告）与断点续刷。
//!
//! ## 套卷从哪来
//!
//! 题库是唯一事实来源。每题的 `sources[]` 里每一项是 `(year, region, paper, seq)`，
//! `papers build` 一次全量取 `question`，在本地按 `(year, region, paper)` 归卷；卷内按
//! `seq` 升序、同 `seq` 按题目 key 字典序排定题序（材料分析题的兄弟题共用 seq 区间，
//! 必须靠 key 兜底才能稳定）。一题可属多卷：它的每个 source 各自归到对应卷；同一卷里
//! 同一题重复出现时只保留最靠前的那一次（见 [`order_questions`]）。
//!
//! ## content_hash 为什么用 FNV-1a
//!
//! 卷的记录 id 由内容哈希派生（`exam_paper:⟨hash⟩`），`papers build` 就是 UPSERT 同一批
//! id，天然幂等，不需要额外自增键或"先查后插"的竞态窗口。FNV-1a 64 位只做一次异或一次
//! 乘法，结果跨平台、跨编译器版本稳定；`DefaultHasher` 之类的标准库哈希明确不保证跨版本
//! 稳定，当持久化 record id 会自己把自己弄丢。输出 16 位小写 hex，可直接当 record key。
//! 它只用于内容指纹，不用于任何安全用途。哈希覆盖 `year|region|title|题目 key 序列`：
//! 语义相同的卷得到同一个 id，题序变化则会得到新 id（旧记录不删，属于内容表重建的自然结果）。
//!
//! ## 为什么答对不进复习调度
//!
//! 套卷考的是整卷节奏下的连续作答，答对是预期结果；把 130 题的连对全灌进 SM-2 会把复习队列
//! 淹没，而复习的输入应该是"一次真实的判断错误"。所以套卷只在答错时调用
//! [`crate::review::on_practice_answer`]（`correct=false`），答对不写 `review_item`。
//! 这是刻意的非对称产品决定，不是漏写；`attempt` 仍然全量落库，套卷统计不依赖 `review_item`。
//!
//! ## 断点续刷
//!
//! 会话的题目队列以快照形式存在 `practice_session.questions`，`cursor` 是"下一题下标"；
//! 每答一题、每跳一题都把 `cursor`（连同计数与累计耗时）写回库，所以 `q` 退出后会话仍是
//! `active`，`resume` 从 `cursor` 接着答，前面答过的题不会重答。`q` 之外的 EOF（管道关闭、
//! Ctrl-D）等价于 `q`。`active` 会话里非 `mode='paper'` 的（练习 / 复习）在 `resume` 列表里
//! 直接跳过，只统计条数，因为它们的续刷入口不属于本模块。
//!
//! `elapsed_ms` 是各题作答耗时的**累计**（跨 resume 保留），不是 `now - started_at`：
//! 隔天续刷时后者会算出十几个小时，对"比建议时长快/慢"没有意义。
//!
//! ## 4.0.1 方言注意
//!
//! - 记录 id 的派生用 `type::record(table, key)`；`type::thing` 在 4.0.1 是**解析错误**。
//! - `SET ... created_at ??= time::now()` 不支持（解析错误），改写成
//!   `created_at = created_at ?? time::now()`。
//! - 会话内 `seq` 用卷内 1 起的题号，与展示的"第 N 题"一致。

use crate::db::{rid_key, Db};
use crate::domain::{self, AnswerInput};
use crate::ui;
use anyhow::{Context, Result};
use shuati_core::model::{Question, Source};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, Write};
use std::time::Instant;
use surrealdb::types::{Datetime, RecordId, SurrealValue};

/// 卷的来源标记（行测真题）。
const ORIGIN: &str = "xingcezhenti";
/// 一次多语句 UPSERT 的卷数上限：515 卷分 26 批，单请求体量可控。
const UPSERT_BATCH: usize = 20;
/// 建议时长的锚点：行测 130 题 / 120 分钟。
const ANCHOR_QUESTIONS: f64 = 130.0;
const ANCHOR_MINUTES: f64 = 120.0;
/// 建议时长的钳位区间（分钟）。
const DURATION_LO: i64 = 60;
const DURATION_HI: i64 = 180;
/// `resume` 一次列出多少条可续会话。
const RESUME_LIMIT: i64 = 20;

// ============================================================
// 纯逻辑（无 DB，必须可单测）
// ============================================================

/// FNV-1a 64 位哈希，输出 16 位小写 hex。稳定、跨版本不变，可当 record key。
pub fn fnv1a64_hex(s: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in s.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// 一份卷的内容规格：聚合结果、[`content_hash`] 的输入、UPSERT 的数据来源。
///
/// `questions` 是排好序并去重后的题目 record key 字符串（`question:abc`），
/// `seqs[i]` 是 `questions[i]` 在原始卷里的题号。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaperSpec {
    pub title: String,
    pub year: i64,
    pub region: String,
    pub modules: Vec<String>,
    pub questions: Vec<String>,
    pub seqs: Vec<i64>,
}

/// 卷的内容指纹：`fnv1a64_hex("{year}|{region}|{title}|{keys joined by ,}")`。
///
/// 题目顺序参与哈希，所以题序变了就是另一份卷；`modules` / `duration_min` 不参与，
/// 它们由题量与顺序派生。
pub fn content_hash(spec: &PaperSpec) -> String {
    fnv1a64_hex(&format!(
        "{}|{}|{}|{}",
        spec.year,
        spec.region,
        spec.title,
        spec.questions.join(",")
    ))
}

/// 按 `seq` 升序、同 `seq` 按题目 key 字典序排序，返回去重后的题目 key 序列。
///
/// 去重保留排序后第一次出现的那一项（即题号最小的那次），避免同一题在一份卷里出现两遍。
pub fn order_questions(items: &[(i64, String)]) -> Vec<String> {
    ordered_pairs(items).into_iter().map(|(_, key)| key).collect()
}

/// [`order_questions`] 的带题号版本：返回 `(seq, key)`，与 [`PaperSpec::seqs`] 对齐。
fn ordered_pairs(items: &[(i64, String)]) -> Vec<(i64, String)> {
    let mut sorted: Vec<(i64, String)> = items.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut seen: BTreeSet<String> = BTreeSet::new();
    sorted.retain(|(_, key)| seen.insert(key.clone()));
    sorted
}

/// 建议时长（分钟）：`round(题量 × 120 / 130)`，钳在 `[60, 180]`。
///
/// 锚点是行测"130 题 / 120 分钟"。题量极少时下限 60，题量爆炸时上限 180，
/// 避免 1 题 1 分钟或 300 题 4 小时的荒谬读数。
pub fn duration_min(question_count: i64) -> i64 {
    let count = question_count.max(0) as f64;
    let minutes = (count * ANCHOR_MINUTES / ANCHOR_QUESTIONS).round() as i64;
    minutes.clamp(DURATION_LO, DURATION_HI)
}

/// 秒数格式化为 `12:34`（不足 1 小时）或 `1:02:03`（过了 1 小时）。负数按 0 处理。
pub fn fmt_clock(secs: i64) -> String {
    let total = secs.max(0);
    let (hours, minutes, seconds) = (total / 3600, (total % 3600) / 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// 千分位（报告里的 28,665）。
fn thousands(n: i64) -> String {
    let digits = n.abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    if n < 0 {
        format!("-{out}")
    } else {
        out
    }
}

/// 按字符截断（不切断中文），超长补省略号。
fn preview_chars(s: &str, max: usize) -> String {
    let text = s.trim();
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}…")
}

/// 与建议时长的对比语（`比建议时长快/慢 X 分钟`）。
fn pace_note(suggested_min: i64, elapsed_ms: i64) -> String {
    let used_min = (elapsed_ms.max(0) + 30_000) / 60_000;
    match suggested_min - used_min {
        diff if diff > 0 => format!("比建议时长快 {diff} 分钟"),
        0 => "与建议时长持平".to_string(),
        diff => format!("比建议时长慢 {} 分钟", -diff),
    }
}

// ============================================================
// 行结构
// ============================================================

/// `SELECT id, module, sources FROM question` 的一行。
#[derive(Debug, Clone, SurrealValue)]
struct QuestionRow {
    id: RecordId,
    module: String,
    sources: Vec<Source>,
}

/// 卷列表 / 选卷用的轻量行。
#[derive(Debug, Clone, SurrealValue)]
struct PaperBrief {
    id: RecordId,
    title: String,
    year: i64,
    region: String,
    question_count: i64,
    duration_min: Option<i64>,
    modules: Vec<String>,
}

/// 开卷用的完整行（含题目队列）。
#[derive(Debug, Clone, SurrealValue)]
struct PaperFull {
    id: RecordId,
    title: String,
    duration_min: Option<i64>,
    questions: Vec<RecordId>,
}

/// UPSERT 的绑定体：一条 `$pN` 参数。
#[derive(Debug, Clone, SurrealValue)]
struct PaperBind {
    hash: String,
    title: String,
    year: i64,
    region: String,
    modules: Vec<String>,
    count: i64,
    duration: i64,
    questions: Vec<RecordId>,
}

/// `SELECT question, correct FROM attempt WHERE session = $s`
#[derive(Debug, Clone, SurrealValue)]
struct AttemptRow {
    question: RecordId,
    correct: bool,
}

/// `SELECT id, module FROM question WHERE id IN $ids`
#[derive(Debug, Clone, SurrealValue)]
struct ModuleRow {
    id: RecordId,
    module: String,
}

/// `SELECT ... FROM practice_session WHERE status = 'active'`
#[derive(Debug, Clone, SurrealValue)]
struct ActiveSessionRow {
    id: RecordId,
    mode: String,
    title: Option<String>,
    paper: Option<RecordId>,
    questions: Vec<RecordId>,
    cursor: i64,
    elapsed_ms: i64,
    question_count: i64,
    started_at: Datetime,
}

/// 一次套卷作答的运行态（起卷与续刷共用）。
#[derive(Debug, Clone)]
struct PaperSession {
    id: RecordId,
    paper: Option<RecordId>,
    title: String,
    duration: i64,
    questions: Vec<RecordId>,
    cursor: usize,
    answered: i64,
    correct: i64,
    elapsed_ms: i64,
}

/// 逐模块统计。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ModuleStat {
    total: i64,
    answered: i64,
    correct: i64,
}

// ============================================================
// 聚合（纯函数，便于单测）
// ============================================================

/// 归卷键：`(year, region, paper)`。
type PaperKey = (i64, String, String);

/// 单卷聚合中间态。
#[derive(Debug, Default)]
struct PaperAccum {
    /// 卷内出现的 `(seq, 题目 key)`，允许重复，排序时再去重。
    items: Vec<(i64, String)>,
    /// 模块按题目首次出现顺序去重。
    modules: Vec<String>,
}

/// 把 `question` 行按 `(year, region, paper)` 归卷。
///
/// 输入顺序决定 `modules` 的"首次出现顺序"，调用方先按题目 key 排序再传进来，
/// 否则同一份卷两次生成可能写出不同的 `modules` 数组。
fn aggregate(rows: &[QuestionRow]) -> Vec<PaperSpec> {
    let mut acc: BTreeMap<PaperKey, PaperAccum> = BTreeMap::new();
    for row in rows {
        let key = rid_key(&row.id);
        for source in &row.sources {
            let slot = acc
                .entry((source.year, source.region.clone(), source.paper.clone()))
                .or_default();
            slot.items.push((source.seq, key.clone()));
            if !slot.modules.iter().any(|m| m == &row.module) {
                slot.modules.push(row.module.clone());
            }
        }
    }
    acc.into_iter()
        .map(|((year, region, title), accum)| {
            let pairs = ordered_pairs(&accum.items);
            PaperSpec {
                title,
                year,
                region,
                modules: accum.modules,
                seqs: pairs.iter().map(|(seq, _)| *seq).collect(),
                questions: pairs.into_iter().map(|(_, key)| key).collect(),
            }
        })
        .collect()
}

// ============================================================
// `papers build`
// ============================================================

/// 多语句 UPSERT 的单条语句：批内下标 `i` 对应绑定参数 `$p{i}`。
fn upsert_statement(i: usize) -> String {
    format!(
        "UPSERT type::record('exam_paper', $p{i}.hash) SET \
         title = $p{i}.title, year = $p{i}.year, region = $p{i}.region, \
         module = NONE, modules = $p{i}.modules, origin = '{ORIGIN}', \
         content_hash = $p{i}.hash, question_count = $p{i}.count, \
         duration_min = $p{i}.duration, questions = $p{i}.questions, \
         created_at = created_at ?? time::now(), updated_at = time::now();\n"
    )
}

/// `papers build`：从题库全量聚合出套卷并幂等 UPSERT。
pub async fn generate_flow(db: &Db, args: &[String], out: &mut impl Write) -> anyhow::Result<()> {
    let _ = args; // 目前没有子参数，保留入参以便后续加 `--force` 之类
    let before = count_papers(db).await?;
    writeln!(out, "正在扫描题库（question.sources）…")?;

    let mut rows: Vec<QuestionRow> = db
        .client()
        .query("SELECT id, module, sources FROM question")
        .await
        .context("读取题库失败")?
        .take(0)
        .context("解析题库行失败（id / module / sources 结构异常）")?;
    if rows.is_empty() {
        writeln!(out, "题库为空：question 表没有记录，无法生成套卷。")?;
        return Ok(());
    }
    // 固定扫描顺序，保证 `modules` 的"首次出现顺序"可复现。
    rows.sort_by_key(|row| rid_key(&row.id));

    let multiple_sources = rows.iter().filter(|row| row.sources.len() > 1).count();
    let specs = aggregate(&rows);
    let references: i64 = specs.iter().map(|s| s.questions.len() as i64).sum();
    let mut by_key: HashMap<String, RecordId> = HashMap::with_capacity(rows.len());
    for row in &rows {
        by_key.insert(rid_key(&row.id), row.id.clone());
    }

    for chunk in specs.chunks(UPSERT_BATCH) {
        let mut sql = String::new();
        for i in 0..chunk.len() {
            sql.push_str(&upsert_statement(i));
        }
        let mut query = db.client().query(sql);
        for (i, spec) in chunk.iter().enumerate() {
            query = query.bind((format!("p{i}"), bind_of(spec, &by_key)));
        }
        query
            .await
            .context("写入 exam_paper 失败")?
            .check()
            .context("写入 exam_paper 失败（SCHEMAFULL 字段约束）")?;
    }

    let after = count_papers(db).await?;
    writeln!(
        out,
        "已生成/更新 {} 份卷（含 {} 条题目引用，共 {} 题有多个来源）",
        specs.len(),
        thousands(references),
        thousands(multiple_sources as i64)
    )?;

    let mut by_year: BTreeMap<i64, i64> = BTreeMap::new();
    for spec in &specs {
        *by_year.entry(spec.year).or_insert(0) += 1;
    }
    for (year, count) in by_year.iter().rev().take(10) {
        writeln!(out, "{year} 年：{count} 卷")?;
    }
    if by_year.len() > 10 {
        writeln!(out, "…")?;
    }

    let generated = specs.len() as i64;
    if before == generated && after == generated {
        writeln!(
            out,
            "幂等：库中已有 {before} 份卷，与本次一致（重复 UPSERT 未新增记录）"
        )?;
    } else {
        writeln!(out, "完成：upsert 前 {before} 份，upsert 后 {after} 份")?;
    }
    writeln!(out, "提示：输入 papers 查看列表")?;
    Ok(())
}

/// 由规格生成 UPSERT 绑定体；题目 key 用聚合时的 RecordId 还原，避免字符串解析。
fn bind_of(spec: &PaperSpec, by_key: &HashMap<String, RecordId>) -> PaperBind {
    let questions: Vec<RecordId> = spec
        .questions
        .iter()
        .filter_map(|key| by_key.get(key).cloned())
        .collect();
    PaperBind {
        hash: content_hash(spec),
        title: spec.title.clone(),
        year: spec.year,
        region: spec.region.clone(),
        modules: spec.modules.clone(),
        count: questions.len() as i64,
        duration: duration_min(spec.questions.len() as i64),
        questions,
    }
}

async fn count_papers(db: &Db) -> Result<i64> {
    let rows: Vec<CountRow> = db
        .client()
        .query("SELECT count() AS total FROM exam_paper GROUP ALL")
        .await?
        .take(0)?;
    Ok(rows.into_iter().next().map(|row| row.total).unwrap_or(0))
}

#[derive(Debug, SurrealValue)]
struct CountRow {
    total: i64,
}

// ============================================================
// `papers [关键词]`
// ============================================================

/// `papers [关键词]`：按年份降序、卷名字典序列出套卷，支持标题 / 地区关键词过滤。
pub async fn list_flow(db: &Db, args: &[String], out: &mut impl Write) -> anyhow::Result<()> {
    let keyword = args.join(" ");
    let keyword = keyword.trim();
    let all = fetch_papers(db).await?;
    if all.is_empty() {
        writeln!(out, "没有匹配的卷。先运行 papers build 从题库生成套卷。")?;
        return Ok(());
    }
    let needle = keyword.to_lowercase();
    let matched = keyword_matches(&all, &needle);
    if matched.is_empty() {
        writeln!(out, "没有匹配的卷。先运行 papers build 从题库生成套卷。")?;
        return Ok(());
    }

    if needle.is_empty() {
        writeln!(
            out,
            "共 {} 份卷（papers <关键词> 过滤，paper <序号> 开卷）：",
            matched.len()
        )?;
    } else {
        writeln!(
            out,
            "共 {} 份卷匹配“{keyword}”（序号是全表序号，可直接 paper <序号> 开卷）：",
            matched.len()
        )?;
    }
    for (ordinal, paper) in &matched {
        writeln!(
            out,
            "  {} {}",
            ui::paint(ui::Tone::Accent, &format!("{:>3}.", ordinal + 1)),
            paper_line(paper)
        )?;
    }
    Ok(())
}

/// 关键词过滤，返回 `(全表 0 起序号, 卷)`。
///
/// 序号必须是全表序号而不是过滤结果的序号，否则 `papers 国考` 里看到的"1"和
/// `paper 1` 实际开的那份卷不是同一份。
fn keyword_matches<'a>(papers: &'a [PaperBrief], needle: &str) -> Vec<(usize, &'a PaperBrief)> {
    papers
        .iter()
        .enumerate()
        .filter(|(_, paper)| {
            needle.is_empty()
                || paper.title.to_lowercase().contains(needle)
                || paper.region.to_lowercase().contains(needle)
        })
        .collect()
}

/// 卷列表的一行：`2023 年·选调·126 题·5 模块·建议 116 分钟  卷名`。
fn paper_line(paper: &PaperBrief) -> String {
    format!(
        "{} 年·{}·{} 题·{} 模块·建议 {} 分钟  {}",
        paper.year,
        paper.region,
        paper.question_count,
        paper.modules.len(),
        paper_duration(paper),
        preview_chars(&paper.title, 40)
    )
}

fn paper_duration(paper: &PaperBrief) -> i64 {
    paper
        .duration_min
        .unwrap_or_else(|| duration_min(paper.question_count))
}

/// 列表与序号选择共用同一条排序：年份降序、卷名升序、地区兜底（三者合起来唯一）。
async fn fetch_papers(db: &Db) -> Result<Vec<PaperBrief>> {
    Ok(db
        .client()
        .query(
            "SELECT id, title, year, region, question_count, duration_min, modules \
             FROM exam_paper ORDER BY year DESC, title ASC, region ASC",
        )
        .await?
        .take(0)?)
}

// ============================================================
// 表格屏（全屏 TUI）用的投影
// ============================================================

/// 套卷表格屏的一行。
///
/// `ordinal` 是**全表**序号（1 起），与 `papers` 列表里看到的编号、`paper <序号>`
/// 接受的选择器是同一套：`keyword_matches` 特意保留全表序号而不是过滤结果的序号，
/// 表格屏没有过滤，这里同样从全表计数，避免两处编号将来各走一边。
///
/// 标题在这里保持**原文**：截断要看终端宽度，属于渲染层的事（`tui::tables` 按显示宽度
/// 截断），数据层不该假装知道自己有多少列。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaperRow {
    /// 1 起的全表序号
    pub ordinal: usize,
    pub year: i64,
    pub region: String,
    pub question_count: i64,
    /// 建议分钟（卷上没写时按题量折算，与 `paper_duration` 同口径）
    pub minutes: i64,
    pub title: String,
}

/// 套卷列表（表格屏取数）：与 [`list_flow`] 同一排序、同一套序号。
pub async fn paper_rows(db: &Db) -> Result<Vec<PaperRow>> {
    let papers = fetch_papers(db).await?;
    Ok(papers
        .iter()
        .enumerate()
        .map(|(index, paper)| PaperRow {
            ordinal: index + 1,
            year: paper.year,
            region: paper.region.clone(),
            question_count: paper.question_count,
            minutes: paper_duration(paper),
            title: paper.title.clone(),
        })
        .collect())
}

// ============================================================
// `paper <序号|关键词>`
// ============================================================

/// `paper <序号|关键词>`：按序号或关键词选卷，建 `practice_session(mode='paper')` 后逐题作答。
pub async fn start_flow(
    db: &Db,
    device_id: &str,
    args: &[String],
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let selector = args.join(" ");
    let selector = selector.trim();
    if selector.is_empty() {
        writeln!(out, "用法：paper <序号|关键词>（输入 papers 查看卷列表）")?;
        return Ok(());
    }

    let Some(paper_id) = resolve_paper_id(db, selector, out, "开卷").await? else {
        return Ok(());
    };

    let Some(paper) = load_paper(db, &paper_id).await? else {
        writeln!(out, "卷记录读取失败（可能已被重建），请重新运行 papers 查看列表。")?;
        return Ok(());
    };
    if paper.questions.is_empty() {
        writeln!(out, "卷《{}》没有题目引用，跳过。", paper.title)?;
        return Ok(());
    }

    let duration = paper
        .duration_min
        .unwrap_or_else(|| duration_min(paper.questions.len() as i64));
    let session_id = create_paper_session(db, device_id, &paper).await?;
    let mut session = PaperSession {
        id: session_id,
        paper: Some(paper.id.clone()),
        title: paper.title.clone(),
        duration,
        questions: paper.questions.clone(),
        cursor: 0,
        answered: 0,
        correct: 0,
        elapsed_ms: 0,
    };
    writeln!(
        out,
        "开始套卷：{} · {} 题 · 建议 {} 分钟（字母作答，s 跳过，q 保存退出）",
        session.title,
        session.questions.len(),
        session.duration
    )?;
    run_session(db, device_id, &mut session, input, out).await
}

// ============================================================
// TUI 入口：套卷的公开薄封装（只增不改，行内流程仍走 start_flow/run_session）
// ============================================================

/// TUI 驱动一套卷所需的最小状态。
///
/// 语义与行内一致：每题落 attempt、**只有答错才送复习调度**、`q` 保存 cursor 并保持
/// `active`、答完走 `finish_and_report` 那套交卷写入。
#[derive(Debug, Clone)]
pub struct PaperHandle {
    pub id: RecordId,
    pub paper: Option<RecordId>,
    pub title: String,
    pub duration: i64,
    pub questions: Vec<RecordId>,
    pub cursor: usize,
    pub answered: i64,
    pub correct: i64,
    pub elapsed_ms: i64,
}

impl PaperHandle {
    fn session(&self) -> PaperSession {
        PaperSession {
            id: self.id.clone(),
            paper: self.paper.clone(),
            title: self.title.clone(),
            duration: self.duration,
            questions: self.questions.clone(),
            cursor: self.cursor,
            answered: self.answered,
            correct: self.correct,
            elapsed_ms: self.elapsed_ms,
        }
    }
}

/// 开新卷：解析「序号 / 关键词」→ 建会话。解析失败返回 `None`（提示已写进内部 sink）。
pub async fn prepare(db: &Db, device_id: &str, selector: &str) -> Result<Option<PaperHandle>> {
    let mut sink = Vec::new();
    let Some(paper_id) = resolve_paper_id(db, selector, &mut sink, "开卷").await? else {
        let text = String::from_utf8_lossy(&sink).into_owned();
        return Err(anyhow::anyhow!("{}", text.trim()));
    };
    let Some(paper) = load_paper(db, &paper_id).await? else {
        return Err(anyhow::anyhow!("卷记录读取失败（可能已被重建）"));
    };
    if paper.questions.is_empty() {
        return Err(anyhow::anyhow!("卷《{}》没有题目引用", paper.title));
    }
    let duration = paper
        .duration_min
        .unwrap_or_else(|| duration_min(paper.questions.len() as i64));
    let session_id = create_paper_session(db, device_id, &paper).await?;
    Ok(Some(PaperHandle {
        id: session_id,
        paper: Some(paper.id.clone()),
        title: paper.title.clone(),
        duration,
        questions: paper.questions.clone(),
        cursor: 0,
        answered: 0,
        correct: 0,
        elapsed_ms: 0,
    }))
}

/// 续最近一条 `active` 的套卷会话（等价于行内 `resume` 的第一条）。
pub async fn resume_latest(db: &Db) -> Result<Option<PaperHandle>> {
    let rows = fetch_active_sessions(db).await?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(None);
    };
    let total = total_of(&row);
    Ok(Some(PaperHandle {
        id: row.id.clone(),
        paper: row.paper.clone(),
        title: row
            .title
            .clone()
            .unwrap_or_else(|| "（未命名套卷）".to_string()),
        duration: 0,
        questions: row.questions.clone(),
        cursor: row.cursor.clamp(0, total) as usize,
        answered: 0,
        correct: 0,
        elapsed_ms: row.elapsed_ms.max(0),
    }))
}

/// 一题落库：attempt + （答错时）复习调度 + 推进 cursor + 保存进度。
pub async fn record_answer(
    db: &Db,
    handle: &mut PaperHandle,
    index: usize,
    chosen: &[String],
    correct: bool,
    elapsed_ms: i64,
    device_id: &str,
) -> Result<()> {
    let question = handle
        .questions
        .get(index)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("题号越界：{index}"))?;
    let session = handle.session();
    create_attempt(
        db,
        device_id,
        &session,
        &question,
        index + 1,
        chosen,
        correct,
        elapsed_ms,
    )
    .await?;
    if !correct {
        // 套卷只把答错送进复习调度；答对是预期结果，不写 review_item。
        crate::review::on_practice_answer(db, &question, false, device_id).await?;
    }
    handle.answered += 1;
    if correct {
        handle.correct += 1;
    }
    handle.elapsed_ms += elapsed_ms;
    handle.cursor = (index + 1).min(handle.questions.len());
    save_progress(db, handle).await
}

/// 保存 cursor / 计数 / 累计耗时（会话保持 `active`）。
pub async fn save_progress(db: &Db, handle: &PaperHandle) -> Result<()> {
    let session = handle.session();
    persist_progress(db, &session).await
}

/// 交卷：与行内 `finish_and_report` 同一套写入（计数由 attempts 汇总）。
pub async fn finish(db: &Db, handle: &PaperHandle) -> Result<()> {
    let session = handle.session();
    let mut sink = Vec::new();
    finish_and_report(db, &session, &mut sink).await
}

/// 解析卷选择器（全表序号或关键词）。
///
/// 找不到 / 有歧义时已经把提示打进 `out`，返回 `None`；`action_hint` 决定提示里
/// 出现的动词（`开卷` / `看复盘`），保证两种入口的文案各自自然。
async fn resolve_paper_id(
    db: &Db,
    selector: &str,
    out: &mut impl Write,
    action_hint: &str,
) -> Result<Option<RecordId>> {
    match selector.parse::<usize>() {
        Ok(index) => match pick_by_index(db, index).await? {
            Some(id) => Ok(Some(id)),
            None => {
                writeln!(out, "没有第 {index} 份卷（输入 papers 查看卷列表）")?;
                Ok(None)
            }
        },
        Err(_) => {
            let all = fetch_papers(db).await?;
            if all.is_empty() {
                writeln!(out, "没有匹配的卷。先运行 papers build 从题库生成套卷。")?;
                return Ok(None);
            }
            let needle = selector.to_lowercase();
            let matched = keyword_matches(&all, &needle);
            match matched.len() {
                0 => {
                    writeln!(out, "没有匹配“{selector}”的卷（输入 papers 查看卷列表）")?;
                    Ok(None)
                }
                1 => Ok(Some(matched[0].1.id.clone())),
                n => {
                    writeln!(out, "匹配到 {n} 份卷，请用序号指定：")?;
                    for (ordinal, paper) in &matched {
                        writeln!(out, "  {}. {}", ordinal + 1, paper_line(paper))?;
                    }
                    writeln!(out, "输入 paper <序号> {action_hint}（序号与 papers 列表一致）。")?;
                    Ok(None)
                }
            }
        }
    }
}

// ============================================================
// 套卷复盘：交卷后按卷回看错题
// ============================================================

/// 复盘用的错题行（attempt + 题目）
struct WrongEntry {
    /// 完整题目（单题/整卷重练都直接交给 drill）
    full: Question,
    seq: Option<i64>,
    module: String,
    stem: String,
    chosen: String,
    answer: String,
}

#[derive(Debug, SurrealValue)]
struct WrongAttemptRow {
    question: RecordId,
    chosen: Vec<String>,
    seq: Option<i64>,
}

#[derive(Debug, SurrealValue)]
struct AnswerRow {
    id: RecordId,
    module: String,
    stem: String,
    options: Vec<ShOption>,
    answer: Vec<String>,
}

#[derive(Debug, Clone, SurrealValue)]
struct ShOption {
    key: String,
    text: String,
}

/// 取某场会话的错题（按卷内题序）
async fn fetch_wrong_entries(db: &Db, session: &RecordId) -> Result<Vec<WrongEntry>> {
    let rows: Vec<WrongAttemptRow> = db
        .client()
        .query(
            "SELECT question, chosen, seq FROM attempt \
             WHERE session = $s AND correct = false ORDER BY seq",
        )
        .bind(("s", session.clone()))
        .await?
        .take(0)?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<RecordId> = rows.iter().map(|r| r.question.clone()).collect();
    let questions: Vec<AnswerRow> = db
        .client()
        .query("SELECT id, module, stem, options, answer FROM question WHERE id IN $ids")
        .bind(("ids", ids))
        .await?
        .take(0)?;
    let by_id: std::collections::HashMap<String, &AnswerRow> = questions
        .iter()
        .map(|q| (crate::db::rid_key(&q.id), q))
        .collect();
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(q) = by_id.get(&crate::db::rid_key(&row.question)) else {
            continue;
        };
        let as_question = Question {
            id: Some(q.id.clone()),
            module: q.module.clone(),
            qtype: "single".into(),
            stem: q.stem.clone(),
            options: q
                .options
                .iter()
                .map(|o| shuati_core::model::QuestionOption {
                    key: o.key.clone(),
                    text: o.text.clone(),
                })
                .collect(),
            answer: q.answer.clone(),
            explanation: None,
            sources: vec![],
            weight: 1,
            tags: vec![],
            images: vec![],
            hash: String::new(),
            dup_candidates: vec![],
            qid: None,
            material_id: None,
        };
        entries.push(WrongEntry {
            seq: row.seq,
            module: q.module.clone(),
            stem: ui::stem_preview(&as_question, 44),
            chosen: ui::format_answer(&as_question, &row.chosen),
            answer: ui::format_answer(&as_question, &q.answer),
            full: as_question,
        });
    }
    Ok(entries)
}

/// 打印错题复盘：按模块分组，`limit` 控制条数（交卷后只给前几条，完整版看 `papers review`）
fn print_wrong_review<W: Write>(
    out: &mut W,
    title: &str,
    entries: &[WrongEntry],
    limit: usize,
) -> Result<usize> {
    if entries.is_empty() {
        return Ok(0);
    }
    let mut order: Vec<String> = Vec::new();
    for e in entries {
        if !order.contains(&e.module) {
            order.push(e.module.clone());
        }
    }
    writeln!(out)?;
    ui::rule(
        out,
        &format!("错题复盘 · {title}"),
        &format!("{} 题", entries.len()),
    )?;
    let mut shown = 0;
    for module in &order {
        if shown >= limit {
            break; // 到条数上限就不再打印空分组标题
        }
        let group: Vec<&WrongEntry> = entries.iter().filter(|e| &e.module == module).collect();
        writeln!(
            out,
            "  {} {}",
            ui::paint(ui::Tone::Title, module),
            ui::paint(ui::Tone::Bad, &format!("错 {} 题", group.len()))
        )?;
        for e in group {
            if shown >= limit {
                break;
            }
            let seq = e.seq.map(|s| format!("#{s}")).unwrap_or_else(|| "-".into());
            writeln!(
                out,
                "    {} {} 你选 {} → 正确 {}",
                ui::paint(ui::Tone::Dim, &seq),
                ui::paint(ui::Tone::Bad, "✗"),
                e.chosen,
                ui::paint(ui::Tone::Ok, &e.answer)
            )?;
            writeln!(out, "       {}", ui::paint(ui::Tone::Dim, &e.stem))?;
            shown += 1;
        }
    }
    if entries.len() > limit {
        writeln!(
            out,
            "  {}",
            ui::paint(
                ui::Tone::Dim,
                &format!("…… 还有 {} 题，papers review 看完整复盘", entries.len() - limit)
            )
        )?;
    }
    Ok(entries.len())
}

/// `papers review <序号|关键词>`：回看某卷最近一次交卷的错题
pub async fn review_flow(
    db: &Db,
    device_id: &str,
    args: &[String],
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let selector = args.join(" ");
    let selector = selector.trim();
    if selector.is_empty() {
        writeln!(out, "用法：papers review <序号|关键词>（先 papers 看列表）")?;
        return Ok(());
    }
    let Some(paper_id) = resolve_paper_id(db, selector, out, "看复盘").await? else {
        return Ok(());
    };
    let Some(paper) = load_paper(db, &paper_id).await? else {
        writeln!(out, "卷记录读取失败（可能已被重建），请重新运行 papers 查看列表。")?;
        return Ok(());
    };

    #[derive(Debug, SurrealValue)]
    struct SessionRow {
        id: RecordId,
        finished_at: Option<Datetime>,
        answered_count: i64,
        correct_count: i64,
        device_id: Option<String>,
    }
    let rows: Vec<SessionRow> = db
        .client()
        .query(
            "SELECT id, finished_at, answered_count, correct_count, device_id \
             FROM practice_session \
             WHERE mode = 'paper' AND status = 'finished' AND paper = $p \
             ORDER BY finished_at DESC LIMIT 1",
        )
        .bind(("p", paper.id.clone()))
        .await?
        .take(0)?;
    let Some(session) = rows.into_iter().next() else {
        writeln!(
            out,
            "卷《{}》还没有交卷记录：先 paper <序号> 做一遍，交卷后就能在这里看错题。",
            paper.title
        )?;
        return Ok(());
    };
    writeln!(
        out,
        "\n{}",
        ui::paint(
            ui::Tone::Dim,
            &format!(
                "最近一次交卷：答 {} / 对 {} · {}",
                session.answered_count,
                session.correct_count,
                session
                    .device_id
                    .map(|d| format!("设备 {d}"))
                    .unwrap_or_else(|| "未知设备".into())
            )
        )
    )?;
    let entries = fetch_wrong_entries(db, &session.id).await?;
    let wrong = print_wrong_review(out, &paper.title, &entries, usize::MAX)?;
    if wrong == 0 {
        writeln!(out, "{}", ui::paint(ui::Tone::Ok, "这卷全对，没有错题。"))?;
        return Ok(());
    }

    // 复盘之后可以直接挑一题重练：只问卷内题号，回车结束
    let seqs: Vec<String> = entries
        .iter()
        .filter_map(|e| e.seq.map(|s| s.to_string()))
        .collect();
    // 错题号只列前 8 个，避免 20 题时提示行被撑到换行
    let shown: Vec<&str> = seqs.iter().take(8).map(|s| s.as_str()).collect();
    let more = if seqs.len() > shown.len() {
        format!(" 等 {} 题", seqs.len())
    } else {
        String::new()
    };
    let hint = format!(
        "重练哪一题？（all 全部 / 单个题号 / 3,7 多选，回车结束；错题：{}{more}）> ",
        shown.join(",")
    );
    write!(out, "\n{}", ui::paint(ui::Tone::Dim, &hint))?;
    out.flush()?;
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let picked = line.trim();
    if picked.is_empty() {
        return Ok(());
    }

    // `all` = 整卷错题开一场；`3,7` = 指定几题；单个数字 = 单题
    let (title, selected): (String, Vec<Question>) = if picked.eq_ignore_ascii_case("all")
        || picked == "*"
        || picked == "全部"
    {
        let mut ordered: Vec<&WrongEntry> = entries.iter().collect();
        ordered.sort_by_key(|e| e.seq.unwrap_or(i64::MAX));
        (
            format!("重练 · {} 全部错题", paper.title),
            ordered.into_iter().map(|e| e.full.clone()).collect(),
        )
    } else {
        let mut picked_entries: Vec<&WrongEntry> = Vec::new();
        for part in picked.split([',', '，', ' ']).filter(|p| !p.is_empty()) {
            let Ok(seq) = part.parse::<i64>() else {
                writeln!(
                    out,
                    "{}",
                    ui::paint(
                        ui::Tone::Warn,
                        &format!("无法识别的题号 {part:?}（可输入 all / 单个题号 / 3,7 这样的列表）")
                    )
                )?;
                return Ok(());
            };
            match entries.iter().find(|e| e.seq == Some(seq)) {
                Some(entry) => picked_entries.push(entry),
                None => {
                    writeln!(
                        out,
                        "{}",
                        ui::paint(
                            ui::Tone::Warn,
                            &format!("这卷第 {seq} 题不在错题里（可选：{}）", seqs.join(","))
                        )
                    )?;
                    return Ok(());
                }
            }
        }
        let label = if picked_entries.len() == 1 {
            format!("重练 · {} #{}", paper.title, picked_entries[0].seq.unwrap_or(0))
        } else {
            format!("重练 · {}", paper.title)
        };
        (
            label,
            picked_entries.into_iter().map(|e| e.full.clone()).collect(),
        )
    };

    if selected.is_empty() {
        return Ok(());
    }
    let module = if selected.iter().all(|q| q.module == selected[0].module) {
        Some(selected[0].module.clone())
    } else {
        None
    };
    writeln!(
        out,
        "{}",
        ui::paint(
            ui::Tone::Dim,
            &format!("—— {}（{} 题）——", title, selected.len())
        )
    )?;
    crate::drill::run_questions(
        db,
        device_id,
        &title,
        module.as_deref(),
        "practice",
        &selected,
        input,
        out,
    )
    .await?;
    let _ = session.finished_at;
    Ok(())
}

async fn pick_by_index(db: &Db, index: usize) -> Result<Option<RecordId>> {
    if index == 0 {
        return Ok(None);
    }
    let rows: Vec<PaperBrief> = db
        .client()
        .query(
            "SELECT id, title, year, region, question_count, duration_min, modules \
             FROM exam_paper ORDER BY year DESC, title ASC, region ASC \
             LIMIT 1 START $skip",
        )
        .bind(("skip", (index - 1) as i64))
        .await?
        .take(0)?;
    Ok(rows.into_iter().next().map(|paper| paper.id))
}

async fn load_paper(db: &Db, id: &RecordId) -> Result<Option<PaperFull>> {
    Ok(db.client().select(id.clone()).await?)
}

/// 建套卷会话：`mode='paper'`、顺序作答、题队列快照 + `cursor=0`。
async fn create_paper_session(db: &Db, device_id: &str, paper: &PaperFull) -> Result<RecordId> {
    let created: Option<RecordId> = db
        .client()
        .query(
            "CREATE practice_session CONTENT {
                mode: 'paper', status: 'active', title: $title, paper: $paper,
                module: NONE, order_mode: 'sequential', weighted: false,
                question_count: $n, questions: $qs, cursor: 0,
                answered_count: 0, correct_count: 0, started_at: time::now(),
                elapsed_ms: 0, device_id: $d, owner: $auth.id, created_at: time::now(),
                updated_at: time::now()
             }",
        )
        .bind(("title", paper.title.clone()))
        .bind(("paper", paper.id.clone()))
        .bind(("n", paper.questions.len() as i64))
        .bind(("qs", paper.questions.clone()))
        .bind(("d", device_id.to_string()))
        .await?
        .take(0)?;
    created.context("创建套卷会话失败：无 id 返回")
}

// ============================================================
// 逐题作答（起卷与续刷共用）
// ============================================================

/// 从 `session.cursor` 起逐题作答，直到交卷或退出。
async fn run_session<I: BufRead, W: Write>(
    db: &Db,
    device_id: &str,
    session: &mut PaperSession,
    input: &mut I,
    out: &mut W,
) -> Result<()> {
    let total = session.questions.len();
    while session.cursor < total {
        let index = session.cursor;
        let question_id = session.questions[index].clone();
        let Some(question) = db.question(&question_id).await? else {
            writeln!(out, "（题目 {} 加载失败，跳过）", rid_key(&question_id))?;
            session.cursor += 1;
            persist_progress(db, session).await?;
            continue;
        };

        let extra = format!(
            "已用 {} / 建议 {} 分钟",
            fmt_clock(session.elapsed_ms / 1000),
            session.duration
        );
        ui::show_question(out, index + 1, total, &question, &extra)?;
        write!(out, "你的答案（字母，s 跳过，q 保存退出）> ")?;
        out.flush()?;

        let started = Instant::now();
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            // EOF 等价于 q：保存进度，会话保持 active。
            persist_progress(db, session).await?;
            saved_notice(out, session.cursor, total)?;
            return Ok(());
        }
        let per_question_ms = started.elapsed().as_millis() as i64;

        match domain::parse_answer_input(&line) {
            AnswerInput::Quit => {
                persist_progress(db, session).await?;
                saved_notice(out, session.cursor, total)?;
                return Ok(());
            }
            AnswerInput::Skip => {
                session.elapsed_ms += per_question_ms;
                session.cursor += 1;
                persist_progress(db, session).await?;
            }
            AnswerInput::Invalid(msg) => {
                writeln!(out, "{msg}，重试（s 跳过 / q 保存退出）")?;
            }
            AnswerInput::Choices(keys) => {
                let correct = domain::grade(&question, &keys);
                create_attempt(
                    db,
                    device_id,
                    session,
                    &question_id,
                    index + 1,
                    &keys,
                    correct,
                    per_question_ms,
                )
                .await?;
                ui::show_verdict(out, &question, &keys, correct)?;
                if !correct {
                    // 套卷只把答错送进复习调度；答对是预期结果，不写 review_item。
                    crate::review::on_practice_answer(db, &question_id, false, device_id).await?;
                }
                session.answered += 1;
                if correct {
                    session.correct += 1;
                }
                session.elapsed_ms += per_question_ms;
                session.cursor += 1;
                persist_progress(db, session).await?;
            }
        }
    }
    finish_and_report(db, session, out).await
}

fn saved_notice(out: &mut impl Write, cursor: usize, total: usize) -> std::io::Result<()> {
    writeln!(
        out,
        "已保存进度（第 {cursor}/{total} 题），输入 resume 继续；要放弃用 resume <序号> drop"
    )
}

/// 每题落一次：`cursor` 是断点续刷的唯一依据，计数与累计耗时一起写回。
async fn persist_progress(db: &Db, session: &PaperSession) -> Result<()> {
    db.client()
        .query(
            "UPDATE $s SET cursor = $cur, answered_count = $a, correct_count = $c, \
             elapsed_ms = $ms, updated_at = time::now()",
        )
        .bind(("s", session.id.clone()))
        .bind(("cur", session.cursor as i64))
        .bind(("a", session.answered))
        .bind(("c", session.correct))
        .bind(("ms", session.elapsed_ms))
        .await?
        .check()?;
    Ok(())
}

/// 套卷的一题作答：`mode='paper'` + `paper` 冗余 + 卷内 1 起题号。
#[allow(clippy::too_many_arguments)]
async fn create_attempt(
    db: &Db,
    device_id: &str,
    session: &PaperSession,
    question: &RecordId,
    seq: usize,
    chosen: &[String],
    correct: bool,
    elapsed_ms: i64,
) -> Result<()> {
    db.client()
        .query(
            "CREATE attempt CONTENT {
                question: $q, session: $s, paper: $p, mode: 'paper', seq: $seq,
                chosen: $c, correct: $ok, elapsed_ms: $ms, review_grade: NONE,
                answered_at: time::now(), device_id: $d, owner: $auth.id,
                created_at: time::now(), updated_at: time::now()
             }",
        )
        .bind(("q", question.clone()))
        .bind(("s", session.id.clone()))
        .bind(("p", session.paper.clone()))
        .bind(("seq", seq as i64))
        .bind(("c", chosen.to_vec()))
        .bind(("ok", correct))
        .bind(("ms", elapsed_ms))
        .bind(("d", device_id.to_string()))
        .await?
        .check()?;
    Ok(())
}

/// 交卷：置 `finished` + 逐模块报告 + 用时对比。
async fn finish_and_report<W: Write>(db: &Db, session: &PaperSession, out: &mut W) -> Result<()> {
    let attempts = fetch_attempts(db, &session.id).await?;
    let (answered, correct, per_question) = tally(&attempts);
    let modules = fetch_modules(db, &session.questions).await?;
    let report = module_report(&session.questions, &modules, &per_question);

    db.client()
        .query(
            "UPDATE $s SET status = 'finished', cursor = $cur, answered_count = $a, \
             correct_count = $c, elapsed_ms = $ms, finished_at = time::now(), \
             updated_at = time::now()",
        )
        .bind(("s", session.id.clone()))
        .bind(("cur", session.questions.len() as i64))
        .bind(("a", answered))
        .bind(("c", correct))
        .bind(("ms", session.elapsed_ms))
        .await?
        .check()?;

    let total = session.questions.len() as i64;
    writeln!(out)?;
    ui::rule(
        out,
        &format!("交卷报告 · {}", session.title),
        &format!("{total} 题"),
    )?;
    // 表格按显示宽度对齐（汉字占两列，`{:<10}` 只数字符会把中文列拉歪）
    writeln!(
        out,
        "  {} | {} | {} | {} | {}",
        ui::pad_display("模块", 14),
        ui::pad_display_right("题量", 4),
        ui::pad_display_right("已答", 4),
        ui::pad_display_right("对", 4),
        ui::pad_display_right("正确率", 6)
    )?;
    for (module, stat) in &report {
        let ratio = if stat.answered > 0 {
            stat.correct as f64 / stat.answered as f64
        } else {
            0.0
        };
        writeln!(
            out,
            "  {} | {:>4} | {:>4} | {:>4} | {:>5.1}% {}",
            ui::pad_display(module, 14),
            stat.total,
            stat.answered,
            stat.correct,
            ui::pct(stat.correct, stat.answered),
            ui::paint(
                if stat.answered > 0 { ui::bar_tone(ratio) } else { ui::Tone::Dim },
                &ui::bar(ratio, 12)
            )
        )?;
    }
    let total_ratio = if answered > 0 {
        correct as f64 / answered as f64
    } else {
        0.0
    };
    writeln!(
        out,
        "  {} | {total:>4} | {answered:>4} | {correct:>4} | {:>5.1}% {}",
        ui::pad_display("总计", 14),
        ui::pct(correct, answered),
        ui::paint(
            if answered > 0 { ui::bar_tone(total_ratio) } else { ui::Tone::Dim },
            &ui::bar(total_ratio, 12)
        )
    )?;
    writeln!(
        out,
        "用时 {}（建议 {} 分钟）· {}",
        fmt_clock(session.elapsed_ms / 1000),
        session.duration,
        pace_note(session.duration, session.elapsed_ms)
    )?;
    // 最弱模块给一句可以直接照抄的下一步（答过的样本 <2 题不评价，避免噪声）
    // 交卷后给一份错题复盘（只给前 6 条，完整的用 papers review）。
    // 放在薄弱模块建议之前，让"错在哪"先于"下一步练什么"。
    let wrong_entries = fetch_wrong_entries(db, &session.id).await?;
    let wrong = print_wrong_review(out, &session.title, &wrong_entries, 6)?;
    if wrong > 0 {
        writeln!(
            out,
            "  {}",
            ui::paint(
                ui::Tone::Dim,
                "完整复盘：papers review <序号>（序号与 papers 列表一致）"
            )
        )?;
    }

    if let Some((module, stat)) = report
        .iter()
        .filter(|(_, stat)| stat.answered >= 2)
        .min_by_key(|(_, stat)| (stat.correct * 1000) / stat.answered.max(1))
    {
        let rate = ui::pct(stat.correct, stat.answered);
        if rate < 60.0 {
            writeln!(
                out,
                "\n{} {} 最弱（{:.1}%）→ 建议：{}",
                ui::paint(ui::Tone::Warn, "薄弱模块"),
                module,
                rate,
                ui::paint(
                    ui::Tone::Accent,
                    &format!("practice {} 20 --wrong", module)
                )
            )?;
        }
    }
    Ok(())
}

async fn fetch_attempts(db: &Db, session: &RecordId) -> Result<Vec<AttemptRow>> {
    Ok(db
        .client()
        .query(
            "SELECT question, correct FROM attempt WHERE session = $s \
             ORDER BY answered_at, updated_at",
        )
        .bind(("s", session.clone()))
        .await?
        .take(0)?)
}

async fn fetch_modules(db: &Db, questions: &[RecordId]) -> Result<BTreeMap<String, String>> {
    if questions.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows: Vec<ModuleRow> = db
        .client()
        .query("SELECT id, module FROM question WHERE id IN $ids")
        .bind(("ids", questions.to_vec()))
        .await?
        .take(0)?;
    Ok(rows
        .into_iter()
        .map(|row| (rid_key(&row.id), row.module))
        .collect())
}

/// 同一题多次作答时后写胜出（查询已按 `answered_at` 排序，后来的覆盖先前的）。
fn tally(attempts: &[AttemptRow]) -> (i64, i64, BTreeMap<String, bool>) {
    let mut per_question: BTreeMap<String, bool> = BTreeMap::new();
    for attempt in attempts {
        per_question.insert(rid_key(&attempt.question), attempt.correct);
    }
    let answered = per_question.len() as i64;
    let correct = per_question.values().filter(|ok| **ok).count() as i64;
    (answered, correct, per_question)
}

/// 逐模块聚合：题量按卷的题目队列算（含未作答），已答 / 对按作答记录算；
/// 模块顺序取卷内首次出现顺序。快照里已删除的题（查不到 module）直接略过。
fn module_report(
    questions: &[RecordId],
    modules: &BTreeMap<String, String>,
    per_question: &BTreeMap<String, bool>,
) -> Vec<(String, ModuleStat)> {
    let mut order: Vec<String> = Vec::new();
    let mut stats: BTreeMap<String, ModuleStat> = BTreeMap::new();
    for question in questions {
        let key = rid_key(question);
        let Some(module) = modules.get(&key) else {
            continue;
        };
        if !stats.contains_key(module) {
            order.push(module.clone());
        }
        let stat = stats.entry(module.clone()).or_default();
        stat.total += 1;
        if let Some(correct) = per_question.get(&key) {
            stat.answered += 1;
            if *correct {
                stat.correct += 1;
            }
        }
    }
    order
        .into_iter()
        .map(|module| {
            let stat = stats.get(&module).cloned().unwrap_or_default();
            (module, stat)
        })
        .collect()
}

// ============================================================
// `resume [序号|drop]`
// ============================================================

/// `resume`：列出可续的套卷会话，`resume <序号>` 从 `cursor` 接着答，`resume <序号> drop` 放弃。
pub async fn resume_flow(
    db: &Db,
    device_id: &str,
    args: &[String],
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let all = fetch_active_sessions(db).await?;
    let (papers, others): (Vec<ActiveSessionRow>, Vec<ActiveSessionRow>) = all
        .into_iter()
        .partition(|row| row.mode == "paper");

    let Some(selector) = args.first().map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        if papers.is_empty() {
            writeln!(out, "没有可续的会话。")?;
        } else {
            writeln!(out, "可续的套卷会话（{} 个）：", papers.len())?;
            for (i, row) in papers.iter().enumerate() {
                writeln!(out, "{}", session_line(i + 1, row))?;
            }
            writeln!(out, "提示：resume <序号> 继续，resume <序号> drop 放弃")?;
        }
        if !others.is_empty() {
            writeln!(
                out,
                "（另有 {} 个未完成的练习 / 复习会话，不支持续刷）",
                others.len()
            )?;
        }
        return Ok(());
    };

    let index = match selector.parse::<usize>() {
        Ok(n) if n >= 1 => n,
        _ => {
            writeln!(out, "用法：resume [序号|drop]（先输入 resume 查看可续会话）")?;
            return Ok(());
        }
    };
    let Some(row) = papers.get(index - 1).cloned() else {
        writeln!(out, "没有第 {index} 个可续会话（输入 resume 查看列表）")?;
        return Ok(());
    };
    let title = row
        .title
        .clone()
        .unwrap_or_else(|| "（未命名套卷）".to_string());
    let total = row.questions.len();

    if args
        .iter()
        .skip(1)
        .any(|arg| arg.eq_ignore_ascii_case("drop"))
    {
        db.client()
            .query(
                "UPDATE $s SET status = 'abandoned', finished_at = time::now(), \
                 updated_at = time::now()",
            )
            .bind(("s", row.id.clone()))
            .await?
            .check()?;
        writeln!(
            out,
            "已放弃会话：{title}（停在第 {}/{} 题）",
            row.cursor.max(0),
            total
        )?;
        return Ok(());
    }

    let attempts = fetch_attempts(db, &row.id).await?;
    let (answered, correct, _) = tally(&attempts);
    let stored_duration = match row.paper.clone() {
        Some(paper) => load_paper(db, &paper).await?.and_then(|full| full.duration_min),
        None => None,
    };
    let duration = stored_duration.unwrap_or_else(|| duration_min(total as i64));
    let mut session = PaperSession {
        id: row.id.clone(),
        paper: row.paper.clone(),
        title: title.clone(),
        duration,
        questions: row.questions.clone(),
        cursor: (row.cursor.max(0) as usize).min(total),
        answered,
        correct,
        elapsed_ms: row.elapsed_ms.max(0),
    };
    writeln!(
        out,
        "继续套卷：{title} · 从第 {} 题开始（共 {} 题，已答 {}，已用 {}）",
        session.cursor + 1,
        total,
        answered,
        fmt_clock(session.elapsed_ms / 1000)
    )?;
    run_session(db, device_id, &mut session, input, out).await
}

async fn fetch_active_sessions(db: &Db) -> Result<Vec<ActiveSessionRow>> {
    Ok(db
        .client()
        .query(
            "SELECT id, mode, title, paper, questions, cursor, elapsed_ms, question_count, \
             started_at FROM practice_session WHERE status = 'active' \
             ORDER BY started_at DESC LIMIT $limit",
        )
        .bind(("limit", RESUME_LIMIT))
        .await?
        .take(0)?)
}

/// `  1. 卷名（126 题）· 进度 37/126 · 已用 12:34 · 开始于 2026-12-01 22:03`
fn session_line(index: usize, row: &ActiveSessionRow) -> String {
    let total = total_of(row);
    let title = row
        .title
        .clone()
        .unwrap_or_else(|| "（未命名套卷）".to_string());
    format!(
        "  {index}. {}（{total} 题）· 进度 {}/{} · 已用 {} · 开始于 {}",
        preview_chars(&title, 30),
        row.cursor.clamp(0, total),
        total,
        fmt_clock(row.elapsed_ms.max(0) / 1000),
        row.started_at
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M")
    )
}

/// 题目总数以快照长度为准，`question_count` 只是冗余。
fn total_of(row: &ActiveSessionRow) -> i64 {
    let snapshot = row.questions.len() as i64;
    if snapshot > 0 {
        snapshot
    } else {
        row.question_count
    }
}

// ============================================================
// 单测
// ============================================================

#[cfg(test)]
mod tests {
    use super::*;
    use shuati_core::model::QuestionOption;

    fn q(id: &str) -> RecordId {
        RecordId::new("question", id)
    }

    fn source(year: i64, region: &str, paper: &str, seq: i64) -> Source {
        Source {
            year,
            region: region.to_string(),
            paper: paper.to_string(),
            seq,
        }
    }

    #[test]
    fn fnv1a64_matches_reference_vectors() {
        // FNV-1a 64 的公开参考向量（空串、单字节 "a"、"abc"）
        assert_eq!(fnv1a64_hex(""), "cbf29ce484222325");
        assert_eq!(fnv1a64_hex("a"), "af63dc4c8601ec8c");
        assert_eq!(fnv1a64_hex("abc"), "e71fa2190541574b");
        assert_eq!(fnv1a64_hex("hello world"), "779a65e7023cd2e7");
        let hex = fnv1a64_hex("hello world");
        assert_eq!(hex.len(), 16);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(!hex.chars().any(|c| c.is_ascii_uppercase()));
    }

    fn spec(questions: &[&str]) -> PaperSpec {
        PaperSpec {
            title: "2023年重庆市选调《行测》题".into(),
            year: 2023,
            region: "选调".into(),
            modules: vec!["常识判断".into()],
            questions: questions.iter().map(|s| s.to_string()).collect(),
            seqs: (0..questions.len()).map(|i| i as i64 + 1).collect(),
        }
    }

    #[test]
    fn content_hash_is_stable_and_order_sensitive() {
        let a = spec(&["question:q1", "question:q2"]);
        let b = spec(&["question:q1", "question:q2"]);
        assert_eq!(content_hash(&a), content_hash(&b), "同输入必须同值");
        assert_eq!(
            content_hash(&a),
            fnv1a64_hex("2023|选调|2023年重庆市选调《行测》题|question:q1,question:q2")
        );
        // 题序变化 → 不同指纹
        let swapped = spec(&["question:q2", "question:q1"]);
        assert_ne!(content_hash(&a), content_hash(&swapped));
        // 题目集合变化 → 不同指纹
        assert_ne!(content_hash(&a), content_hash(&spec(&["question:q1"])));
        // 年份 / 地区变化 → 不同指纹
        let mut other = spec(&["question:q1", "question:q2"]);
        other.year = 2022;
        assert_ne!(content_hash(&a), content_hash(&other));
        other.year = 2023;
        other.region = "国考".into();
        assert_ne!(content_hash(&a), content_hash(&other));
    }

    #[test]
    fn order_questions_sorts_by_seq_then_key_and_dedupes() {
        let items = vec![
            (3, "question:c".to_string()),
            (1, "question:b".to_string()),
            (1, "question:a".to_string()),
            (2, "question:a".to_string()),
            (1, "question:b".to_string()), // 重复项，只保留一次
        ];
        assert_eq!(
            order_questions(&items),
            vec![
                "question:a".to_string(), // seq=1，key 字典序在 b 前
                "question:b".to_string(),
                "question:c".to_string(),
            ]
        );
        assert!(order_questions(&[]).is_empty());
    }

    #[test]
    fn duration_min_clamps_at_both_ends() {
        assert_eq!(duration_min(0), 60);
        assert_eq!(duration_min(1), 60);
        assert_eq!(duration_min(65), 60); // round(60) = 60
        assert_eq!(duration_min(130), 120);
        assert_eq!(duration_min(999), 180);
        assert_eq!(duration_min(-5), 60);
    }

    #[test]
    fn fmt_clock_covers_minutes_and_hours() {
        assert_eq!(fmt_clock(59), "0:59");
        assert_eq!(fmt_clock(754), "12:34");
        assert_eq!(fmt_clock(3723), "1:02:03");
        assert_eq!(fmt_clock(0), "0:00");
        assert_eq!(fmt_clock(-3), "0:00");
    }

    #[test]
    fn thousands_groups_digits() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(515), "515");
        assert_eq!(thousands(28665), "28,665");
        assert_eq!(thousands(8477), "8,477");
        assert_eq!(thousands(1234567), "1,234,567");
    }

    #[test]
    fn preview_chars_keeps_chinese_intact() {
        assert_eq!(preview_chars("短卷名", 40), "短卷名");
        assert_eq!(preview_chars("一二三四五六", 4), "一二三四…");
        assert_eq!(preview_chars("  留白  ", 10), "留白");
    }

    #[test]
    fn pace_note_compares_against_suggestion() {
        assert_eq!(pace_note(120, 60 * 60 * 1000), "比建议时长快 60 分钟");
        assert_eq!(pace_note(120, 60 * 120 * 1000), "与建议时长持平");
        assert_eq!(pace_note(120, 60 * 125 * 1000), "比建议时长慢 5 分钟");
    }

    #[test]
    fn aggregate_groups_by_paper_and_keeps_first_module_order() {
        let rows = vec![
            QuestionRow {
                id: q("a"),
                module: "常识判断".into(),
                sources: vec![source(2023, "选调", "卷A", 2)],
            },
            QuestionRow {
                id: q("b"),
                module: "数量关系".into(),
                sources: vec![source(2023, "选调", "卷A", 1), source(2022, "国考", "卷B", 1)],
            },
            QuestionRow {
                id: q("c"),
                module: "数量关系".into(),
                sources: vec![source(2023, "选调", "卷A", 2)],
            },
        ];
        let specs = aggregate(&rows);
        assert_eq!(specs.len(), 2);
        // BTreeMap 先按 (year, region, title) 排序：2022 卷在前
        assert_eq!(specs[0].title, "卷B");
        assert_eq!(specs[0].questions, vec!["question:b".to_string()]);
        assert_eq!(specs[0].modules, vec!["数量关系"]);
        assert_eq!(specs[1].title, "卷A");
        // seq=2 的两题按 key 字典序；同题（b）在卷A里只有一条
        assert_eq!(
            specs[1].questions,
            vec![
                "question:b".to_string(),
                "question:a".to_string(),
                "question:c".to_string()
            ]
        );
        assert_eq!(specs[1].seqs, vec![1, 2, 2]);
        // 首次出现顺序：a 的模块先出现
        assert_eq!(specs[1].modules, vec!["常识判断", "数量关系"]);
    }

    #[test]
    fn tally_keeps_last_answer_per_question() {
        let attempts = vec![
            AttemptRow {
                question: q("a"),
                correct: false,
            },
            AttemptRow {
                question: q("b"),
                correct: true,
            },
            AttemptRow {
                question: q("a"),
                correct: true,
            },
        ];
        let (answered, correct, per_question) = tally(&attempts);
        assert_eq!(answered, 2);
        assert_eq!(correct, 2);
        assert_eq!(per_question.get("question:a"), Some(&true));
        let empty = tally(&[]);
        assert_eq!((empty.0, empty.1), (0, 0));
        assert!(empty.2.is_empty());
    }

    #[test]
    fn module_report_counts_all_questions_and_skips_missing_modules() {
        let questions = vec![q("a"), q("b"), q("c"), q("gone")];
        let modules: BTreeMap<String, String> = [
            ("question:a".to_string(), "常识判断".to_string()),
            ("question:b".to_string(), "数量关系".to_string()),
            ("question:c".to_string(), "数量关系".to_string()),
        ]
        .into_iter()
        .collect();
        let per_question: BTreeMap<String, bool> = [
            ("question:a".to_string(), true),
            ("question:b".to_string(), false),
        ]
        .into_iter()
        .collect();
        let report = module_report(&questions, &modules, &per_question);
        assert_eq!(report.len(), 2);
        assert_eq!(report[0].0, "常识判断");
        assert_eq!(
            report[0].1,
            ModuleStat {
                total: 1,
                answered: 1,
                correct: 1
            }
        );
        assert_eq!(report[1].0, "数量关系");
        assert_eq!(
            report[1].1,
            ModuleStat {
                total: 2,
                answered: 1,
                correct: 0
            }
        );
    }

    // ---------- 端到端：临时嵌入库（surrealkv 文件），不碰线上 ----------

    const TEST_SCHEMA: &str = r#"
-- 与线上 v1 schema 同构（内容取不到差异即可，细节按 INFO FOR TABLE question 抄）
DEFINE TABLE IF NOT EXISTS question SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS module            ON question TYPE string;
DEFINE FIELD IF NOT EXISTS qtype             ON question TYPE string;
DEFINE FIELD IF NOT EXISTS stem              ON question TYPE string;
DEFINE FIELD IF NOT EXISTS options           ON question TYPE array<object>;
DEFINE FIELD IF NOT EXISTS options.*         ON question TYPE object;
DEFINE FIELD IF NOT EXISTS options.*.key     ON question TYPE string;
DEFINE FIELD IF NOT EXISTS options.*.text    ON question TYPE string;
DEFINE FIELD IF NOT EXISTS answer            ON question TYPE array<string>;
DEFINE FIELD IF NOT EXISTS answer.*          ON question TYPE string;
DEFINE FIELD IF NOT EXISTS explanation       ON question TYPE none | string;
DEFINE FIELD IF NOT EXISTS sources           ON question TYPE array<object>;
DEFINE FIELD IF NOT EXISTS sources.*         ON question TYPE object;
DEFINE FIELD IF NOT EXISTS sources.*.paper   ON question TYPE string;
DEFINE FIELD IF NOT EXISTS sources.*.region  ON question TYPE string;
DEFINE FIELD IF NOT EXISTS sources.*.seq     ON question TYPE int;
DEFINE FIELD IF NOT EXISTS sources.*.year    ON question TYPE int;
DEFINE FIELD IF NOT EXISTS weight            ON question TYPE int;
DEFINE FIELD IF NOT EXISTS tags              ON question TYPE array<string>;
DEFINE FIELD IF NOT EXISTS tags.*            ON question TYPE string;
DEFINE FIELD IF NOT EXISTS images            ON question TYPE array<string>;
DEFINE FIELD IF NOT EXISTS images.*          ON question TYPE string;
DEFINE FIELD IF NOT EXISTS hash              ON question TYPE string;
DEFINE FIELD IF NOT EXISTS dup_candidates    ON question TYPE array;
DEFINE FIELD IF NOT EXISTS qid               ON question TYPE none | int;
DEFINE FIELD IF NOT EXISTS material_id       ON question TYPE none | int;

DEFINE TABLE IF NOT EXISTS exam_paper SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS title          ON exam_paper TYPE string;
DEFINE FIELD IF NOT EXISTS year           ON exam_paper TYPE int;
DEFINE FIELD IF NOT EXISTS region         ON exam_paper TYPE string;
DEFINE FIELD IF NOT EXISTS module         ON exam_paper TYPE option<string>;
DEFINE FIELD IF NOT EXISTS modules        ON exam_paper TYPE array<string>;
DEFINE FIELD IF NOT EXISTS origin         ON exam_paper TYPE option<string>;
DEFINE FIELD IF NOT EXISTS content_hash   ON exam_paper TYPE string;
DEFINE FIELD IF NOT EXISTS question_count ON exam_paper TYPE int;
DEFINE FIELD IF NOT EXISTS duration_min   ON exam_paper TYPE option<int>;
DEFINE FIELD IF NOT EXISTS questions      ON exam_paper TYPE array<record<question>>;
DEFINE FIELD IF NOT EXISTS created_at     ON exam_paper TYPE datetime;
DEFINE FIELD IF NOT EXISTS updated_at     ON exam_paper TYPE datetime;
DEFINE INDEX IF NOT EXISTS idx_exam_paper_hash ON exam_paper FIELDS content_hash UNIQUE;

DEFINE TABLE IF NOT EXISTS practice_session SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS owner          ON practice_session TYPE option<record<user>>;
DEFINE FIELD IF NOT EXISTS mode           ON practice_session TYPE string;
DEFINE FIELD IF NOT EXISTS status         ON practice_session TYPE string;
DEFINE FIELD IF NOT EXISTS title          ON practice_session TYPE option<string>;
DEFINE FIELD IF NOT EXISTS module         ON practice_session TYPE option<string>;
DEFINE FIELD IF NOT EXISTS paper          ON practice_session TYPE option<record<exam_paper>>;
DEFINE FIELD IF NOT EXISTS order_mode     ON practice_session TYPE string;
DEFINE FIELD IF NOT EXISTS weighted       ON practice_session TYPE bool;
DEFINE FIELD IF NOT EXISTS question_count ON practice_session TYPE int;
DEFINE FIELD IF NOT EXISTS questions      ON practice_session TYPE array<record<question>>;
DEFINE FIELD IF NOT EXISTS cursor         ON practice_session TYPE int;
DEFINE FIELD IF NOT EXISTS answered_count ON practice_session TYPE int;
DEFINE FIELD IF NOT EXISTS correct_count  ON practice_session TYPE int;
DEFINE FIELD IF NOT EXISTS started_at     ON practice_session TYPE datetime;
DEFINE FIELD IF NOT EXISTS finished_at    ON practice_session TYPE option<datetime>;
DEFINE FIELD IF NOT EXISTS elapsed_ms     ON practice_session TYPE int;
DEFINE FIELD IF NOT EXISTS device_id      ON practice_session TYPE option<string>;
DEFINE FIELD IF NOT EXISTS created_at     ON practice_session TYPE datetime;
DEFINE FIELD IF NOT EXISTS updated_at     ON practice_session TYPE datetime;

DEFINE TABLE IF NOT EXISTS attempt SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS owner          ON attempt TYPE option<record<user>>;
DEFINE FIELD IF NOT EXISTS question     ON attempt TYPE record<question>;
DEFINE FIELD IF NOT EXISTS session      ON attempt TYPE option<record<practice_session>>;
DEFINE FIELD IF NOT EXISTS paper        ON attempt TYPE option<record<exam_paper>>;
DEFINE FIELD IF NOT EXISTS mode         ON attempt TYPE string;
DEFINE FIELD IF NOT EXISTS seq          ON attempt TYPE option<int>;
DEFINE FIELD IF NOT EXISTS chosen       ON attempt TYPE array<string>;
DEFINE FIELD IF NOT EXISTS correct      ON attempt TYPE bool;
DEFINE FIELD IF NOT EXISTS elapsed_ms   ON attempt TYPE int;
DEFINE FIELD IF NOT EXISTS review_grade ON attempt TYPE option<string>;
DEFINE FIELD IF NOT EXISTS answered_at  ON attempt TYPE datetime;
DEFINE FIELD IF NOT EXISTS device_id    ON attempt TYPE option<string>;
DEFINE FIELD IF NOT EXISTS created_at   ON attempt TYPE datetime;
DEFINE FIELD IF NOT EXISTS updated_at   ON attempt TYPE datetime;

DEFINE TABLE IF NOT EXISTS review_item SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS question         ON review_item TYPE record<question>;
DEFINE FIELD IF NOT EXISTS state            ON review_item TYPE string;
DEFINE FIELD IF NOT EXISTS ease             ON review_item TYPE float;
DEFINE FIELD IF NOT EXISTS interval_days    ON review_item TYPE float;
DEFINE FIELD IF NOT EXISTS repetitions      ON review_item TYPE int;
DEFINE FIELD IF NOT EXISTS lapses           ON review_item TYPE int;
DEFINE FIELD IF NOT EXISTS due_at           ON review_item TYPE datetime;
DEFINE FIELD IF NOT EXISTS last_reviewed_at ON review_item TYPE option<datetime>;
DEFINE FIELD IF NOT EXISTS last_result      ON review_item TYPE option<string>;
DEFINE FIELD IF NOT EXISTS wrong_count      ON review_item TYPE int;
DEFINE FIELD IF NOT EXISTS device_id        ON review_item TYPE option<string>;
DEFINE FIELD IF NOT EXISTS created_at       ON review_item TYPE datetime;
DEFINE FIELD IF NOT EXISTS updated_at       ON review_item TYPE datetime;
DEFINE INDEX IF NOT EXISTS idx_review_item_question ON review_item FIELDS question UNIQUE;
"#;

    /// 建一个临时嵌入库：先用未认证连接（嵌入库默认 owner）写 root 用户，
    /// 再按线上同款凭据用 `Db::connect` 重连并建 schema。全程不碰线上库。
    async fn test_db(tag: &str) -> (Db, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "shuati-paper-test-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let url = format!("surrealkv://{}", dir.display());
        {
            let boot = surrealdb::engine::any::connect(&url)
                .await
                .expect("打开临时嵌入库失败");
            boot.use_ns("shuati").use_db("main").await.expect("选库失败");
            boot.query("DEFINE USER root ON ROOT PASSWORD 'testpw' ROLES OWNER;")
                .await
                .expect("写 root 用户失败")
                .check()
                .expect("写 root 用户失败");
        }
        // bootstrap 连接关闭后引擎异步关库，重连要等 LOCK 释放。
        let mut connected = None;
        for _ in 0..60 {
            match crate::db::connect(&url, "shuati", "main", "root", "testpw", crate::config::AuthMode::Root, "account").await {
                Ok(db) => {
                    connected = Some(db);
                    break;
                }
                Err(_) => {
                    for _ in 0..20 {
                        tokio::task::yield_now().await;
                    }
                }
            }
        }
        let db = connected.expect("连接临时嵌入库失败");
        db.client()
            .query(TEST_SCHEMA)
            .await
            .expect("建 schema 失败")
            .check()
            .expect("建 schema 失败");
        (db, dir)
    }

    #[derive(Debug, SurrealValue)]
    struct SeedQuestion {
        module: String,
        qtype: String,
        stem: String,
        options: Vec<QuestionOption>,
        answer: Vec<String>,
        explanation: Option<String>,
        sources: Vec<Source>,
        weight: i64,
        tags: Vec<String>,
        images: Vec<String>,
        hash: String,
        dup_candidates: Vec<RecordId>,
        qid: Option<i64>,
        material_id: Option<i64>,
    }

    async fn seed(db: &Db, key: &str, module: &str, sources: Vec<Source>) -> RecordId {
        let question = SeedQuestion {
            module: module.to_string(),
            qtype: "single".into(),
            stem: format!("题干-{key}"),
            options: vec![
                QuestionOption {
                    key: "A".into(),
                    text: "甲".into(),
                },
                QuestionOption {
                    key: "B".into(),
                    text: "乙".into(),
                },
            ],
            answer: vec!["A".into()],
            explanation: Some("解析".into()),
            sources,
            weight: 1,
            tags: vec![],
            images: vec![],
            hash: format!("hash-{key}"),
            dup_candidates: vec![],
            qid: None,
            material_id: None,
        };
        let created: Option<RecordId> = db
            .client()
            .query("CREATE type::record('question', $k) CONTENT $q")
            .bind(("k", key.to_string()))
            .bind(("q", question))
            .await
            .expect("写题目失败")
            .take(0)
            .expect("写题目失败");
        created.expect("写题目失败：无 id")
    }

    #[derive(Debug, SurrealValue)]
    struct PaperCheck {
        id: RecordId,
        title: String,
        year: i64,
        region: String,
        module: Option<String>,
        modules: Vec<String>,
        origin: Option<String>,
        content_hash: String,
        question_count: i64,
        duration_min: Option<i64>,
        questions: Vec<RecordId>,
    }

    #[derive(Debug, SurrealValue)]
    struct SessionCheck {
        id: RecordId,
        mode: String,
        status: String,
        title: Option<String>,
        paper: Option<RecordId>,
        module: Option<String>,
        order_mode: String,
        weighted: bool,
        question_count: i64,
        questions: Vec<RecordId>,
        cursor: i64,
        answered_count: i64,
        correct_count: i64,
        finished_at: Option<Datetime>,
        device_id: Option<String>,
    }

    #[derive(Debug, SurrealValue)]
    struct AttemptCheck {
        question: RecordId,
        session: Option<RecordId>,
        paper: Option<RecordId>,
        mode: String,
        seq: Option<i64>,
        chosen: Vec<String>,
        correct: bool,
        review_grade: Option<String>,
    }

    async fn session_of(db: &Db, id: &RecordId) -> SessionCheck {
        db.client()
            .select::<Option<SessionCheck>>(id.clone())
            .await
            .expect("读会话失败")
            .expect("会话不存在")
    }

    async fn attempts_of(db: &Db, id: &RecordId) -> Vec<AttemptCheck> {
        db.client()
            .query(
                "SELECT question, session, paper, mode, seq, chosen, correct, review_grade \
                 FROM attempt WHERE session = $s ORDER BY seq",
            )
            .bind(("s", id.clone()))
            .await
            .expect("读 attempt 失败")
            .take(0)
            .expect("读 attempt 失败")
    }

    #[tokio::test]
    async fn generate_list_and_answer_flows_against_embedded_db() {
        let (db, dir) = test_db("flow").await;
        let device = "test-device";

        let q1 = seed(&db, "q1", "常识判断", vec![source(2023, "选调", "卷A《行测》题", 1)]).await;
        let q2 = seed(&db, "q2", "数量关系", vec![source(2023, "选调", "卷A《行测》题", 2)]).await;
        let q3 = seed(
            &db,
            "q3",
            "数量关系",
            vec![
                source(2023, "选调", "卷A《行测》题", 3),
                source(2022, "国考", "卷B《行测》题", 1),
            ],
        )
        .await;
        let q4 = seed(&db, "q4", "常识判断", vec![source(2023, "选调", "卷A《行测》题", 4)]).await;
        let q5 = seed(&db, "q5", "言语理解", vec![source(2022, "国考", "卷B《行测》题", 2)]).await;

        // ---- papers build ----
        let mut out = Vec::new();
        generate_flow(&db, &[], &mut out).await.expect("generate 失败");
        let text = String::from_utf8(out).expect("输出不是 UTF-8");
        assert!(text.contains("已生成/更新 2 份卷"), "{text}");
        assert!(text.contains("含 6 条题目引用"), "{text}");
        assert!(text.contains("共 1 题有多个来源"), "{text}");
        assert!(text.contains("2023 年：1 卷"), "{text}");
        assert!(text.contains("2022 年：1 卷"), "{text}");
        assert!(text.contains("提示：输入 papers 查看列表"), "{text}");

        let papers: Vec<PaperCheck> = db
            .client()
            .query("SELECT * FROM exam_paper ORDER BY year DESC")
            .await
            .expect("读卷失败")
            .take(0)
            .expect("读卷失败");
        assert_eq!(papers.len(), 2);
        let paper_a = &papers[0];
        assert_eq!(paper_a.title, "卷A《行测》题");
        assert_eq!(paper_a.year, 2023);
        assert_eq!(paper_a.region, "选调");
        assert_eq!(paper_a.module, None, "整卷的 module 必须是 NONE 而不是空串");
        assert_eq!(paper_a.modules, vec!["常识判断", "数量关系"]);
        assert_eq!(paper_a.origin.as_deref(), Some(ORIGIN));
        assert_eq!(paper_a.question_count, 4);
        assert_eq!(paper_a.duration_min, Some(60));
        assert_eq!(
            paper_a.questions,
            vec![q1.clone(), q2, q3.clone(), q4.clone()]
        );
        let expected_hash = fnv1a64_hex(&format!(
            "2023|选调|卷A《行测》题|{}",
            ["q1", "q2", "q3", "q4"]
                .iter()
                .map(|k| format!("question:{k}"))
                .collect::<Vec<_>>()
                .join(",")
        ));
        assert_eq!(paper_a.content_hash, expected_hash);
        assert_eq!(
            rid_key(&paper_a.id),
            format!("exam_paper:{expected_hash}"),
            "记录 id 必须由 content_hash 派生"
        );
        assert_eq!(papers[1].title, "卷B《行测》题");
        assert_eq!(papers[1].questions, vec![q3, q5]);

        // 幂等：再跑一次不新增
        let mut out = Vec::new();
        generate_flow(&db, &[], &mut out)
            .await
            .expect("重复 generate 失败");
        let text = String::from_utf8(out).expect("输出不是 UTF-8");
        assert!(text.contains("幂等"), "{text}");
        let count = count_papers(&db).await.expect("计数失败");
        assert_eq!(count, 2, "重复 build 必须幂等");

        // ---- papers 列表 ----
        let mut out = Vec::new();
        list_flow(&db, &[], &mut out).await.expect("list 失败");
        let text = String::from_utf8(out).expect("输出不是 UTF-8");
        assert!(text.contains("共 2 份卷"), "{text}");
        assert!(
            text.contains("  1. 2023 年·选调·4 题·2 模块·建议 60 分钟  卷A《行测》题"),
            "{text}"
        );
        assert!(
            text.contains("  2. 2022 年·国考·2 题·2 模块·建议 60 分钟  卷B《行测》题"),
            "{text}"
        );

        let mut out = Vec::new();
        list_flow(&db, &["国考".to_string()], &mut out)
            .await
            .expect("关键词过滤失败");
        let text = String::from_utf8(out).expect("输出不是 UTF-8");
        assert!(text.contains("共 1 份卷匹配“国考”"), "{text}");
        // 序号用全表序号：过滤后第 1 行仍然是"2."，与 paper 2 对得上
        assert!(
            text.contains("  2. 2022 年·国考·2 题·2 模块·建议 60 分钟  卷B《行测》题"),
            "{text}"
        );
        assert!(!text.contains("2023 年·选调"), "{text}");

        let mut out = Vec::new();
        list_flow(&db, &["不存在".to_string()], &mut out)
            .await
            .expect("空过滤失败");
        assert_eq!(
            String::from_utf8(out).expect("输出不是 UTF-8"),
            "没有匹配的卷。先运行 papers build 从题库生成套卷。\n"
        );

        // ---- paper 选择：序号越界 / 关键词不唯一 ----
        let mut no_input = std::io::empty();
        let mut out = Vec::new();
        start_flow(&db, device, &["99".to_string()], &mut no_input, &mut out)
            .await
            .expect("越界序号失败");
        assert!(String::from_utf8(out).unwrap().contains("没有第 99 份卷"));

        let mut out = Vec::new();
        start_flow(&db, device, &["行测".to_string()], &mut no_input, &mut out)
            .await
            .expect("多命中失败");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("匹配到 2 份卷"), "{text}");

        // ---- paper 1：答错一题 → 跳过一题 → q 退出 ----
        let mut input = std::io::Cursor::new(b"b\ns\nq\n".to_vec());
        let mut out = Vec::new();
        start_flow(&db, device, &["1".to_string()], &mut input, &mut out)
            .await
            .expect("开卷失败");
        let text = String::from_utf8(out).expect("输出不是 UTF-8");
        assert!(
            text.contains("开始套卷：卷A《行测》题 · 4 题 · 建议 60 分钟"),
            "{text}"
        );
        assert!(
            text.contains("第 1/4 题 · 已用 0:00 / 建议 60 分钟"),
            "{text}"
        );
        assert!(
            text.contains("✗ 错误 你选 B. 乙，正确 A. 甲"),
            "{text}"
        );
        assert!(text.contains("已保存进度（第 2/4 题）"), "{text}");

        let sessions: Vec<SessionCheck> = db
            .client()
            .query("SELECT * FROM practice_session")
            .await
            .expect("读会话失败")
            .take(0)
            .expect("读会话失败");
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.mode, "paper");
        assert_eq!(session.status, "active");
        assert_eq!(session.order_mode, "sequential");
        assert!(!session.weighted);
        assert_eq!(session.module, None);
        assert_eq!(session.title.as_deref(), Some("卷A《行测》题"));
        assert_eq!(
            session.paper.as_ref().map(rid_key),
            Some(rid_key(&paper_a.id))
        );
        assert_eq!(session.questions, paper_a.questions);
        assert_eq!(session.question_count, 4);
        assert_eq!(session.cursor, 2);
        assert_eq!(session.answered_count, 1);
        assert_eq!(session.correct_count, 0);
        assert_eq!(session.device_id.as_deref(), Some(device));
        assert!(session.finished_at.is_none(), "q 退出后会话必须保持 active");

        let attempts = attempts_of(&db, &session.id).await;
        assert_eq!(attempts.len(), 1, "跳过的题不写 attempt");
        assert_eq!(attempts[0].mode, "paper");
        assert_eq!(attempts[0].seq, Some(1));
        assert_eq!(attempts[0].chosen, vec!["B".to_string()]);
        assert!(!attempts[0].correct);
        assert_eq!(attempts[0].review_grade, None);
        assert_eq!(
            attempts[0].session.as_ref().map(rid_key),
            Some(rid_key(&session.id))
        );
        assert_eq!(
            attempts[0].paper.as_ref().map(rid_key),
            Some(rid_key(&paper_a.id))
        );
        assert_eq!(rid_key(&attempts[0].question), rid_key(&q1));

        // 答错进复习调度
        assert_eq!(
            count_papers_of(&db, "review_item").await,
            1,
            "答错应该进复习调度"
        );

        // ---- resume：列出 ----
        let mut out = Vec::new();
        resume_flow(&db, device, &[], &mut no_input, &mut out)
            .await
            .expect("resume 列表失败");
        let text = String::from_utf8(out).expect("输出不是 UTF-8");
        assert!(text.contains("可续的套卷会话（1 个）"), "{text}");
        assert!(text.contains("卷A《行测》题（4 题）"), "{text}");
        assert!(text.contains("进度 2/4"), "{text}");
        assert!(text.contains("开始于"), "{text}");

        // ---- resume 1：接着答完剩下两题 ----
        let mut input = std::io::Cursor::new(b"a\na\n".to_vec());
        let mut out = Vec::new();
        resume_flow(&db, device, &["1".to_string()], &mut input, &mut out)
            .await
            .expect("续刷失败");
        let text = String::from_utf8(out).expect("输出不是 UTF-8");
        assert!(text.contains("继续套卷：卷A《行测》题 · 从第 3 题开始"), "{text}");
        assert!(text.contains("交卷报告 · 卷A《行测》题"), "{text}");
        assert!(text.contains("常识判断"), "{text}");
        assert!(text.contains("数量关系"), "{text}");
        assert!(text.contains("总计"), "{text}");
        assert!(text.contains("比建议时长快 60 分钟"), "{text}");
        // 最弱模块（判断推理/政治理论 25%）应给出一条可照抄的下一步
        assert!(text.contains("薄弱模块"), "{text}");
        assert!(text.contains("--wrong"), "{text}");
        // 交卷后应带一份错题复盘（不含"全对"的卷）
        assert!(text.contains("错题复盘"), "{text}");
        assert!(text.contains("你选 "), "{text}");
        assert!(text.contains("正确 "), "{text}");

        // papers review <序号>：同一份复盘可以随时回看
        let mut out = Vec::new();
        let mut review_input = std::io::Cursor::new(Vec::new());
        review_flow(&db, device, &["1".to_string()], &mut review_input, &mut out)
            .await
            .expect("复盘失败");
        let review = String::from_utf8(out).expect("输出不是 UTF-8");
        assert!(review.contains("最近一次交卷"), "{review}");
        assert!(review.contains("错题复盘"), "{review}");
        assert!(review.contains("#"), "应带卷内题号：{review}");
        // 回车（EOF）不该误开重练
        assert!(!review.contains("练习完成"), "{review}");

        // 复盘里输入一个错题题号 → 直接对这道题开单题重练
        let seq = review
            .split('#')
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .expect("复盘应带 #题号")
            .to_string();
        let mut out = Vec::new();
        let mut redrill_input =
            std::io::Cursor::new(format!("{seq}\na\n").into_bytes());
        review_flow(&db, device, &["1".to_string()], &mut redrill_input, &mut out)
            .await
            .expect("重练失败");
        let redrill = String::from_utf8(out).expect("输出不是 UTF-8");
        assert!(redrill.contains("重练"), "{redrill}");
        assert!(redrill.contains(&format!("#{seq}")), "标题应带题号：{redrill}");
        assert!(redrill.contains("练习完成"), "{redrill}");
        // 重练本身也有一条会话（单题），与交卷那场分开
        #[derive(Debug, surrealdb::types::SurrealValue)]
        struct CountRow {
            n: i64,
        }
        let rows: Vec<CountRow> = db
            .client()
            .query("SELECT count() AS n FROM practice_session GROUP ALL")
            .await
            .expect("读会话数")
            .take(0)
            .expect("解析会话数");
        let n = rows.first().map(|r| r.n).unwrap_or(0);
        assert!(n >= 2, "复盘重练应新建会话，实际 {n}");

        // 输入 all → 整卷错题开一场（这卷只有 1 道错题，所以是一场 1 题会话）
        let mut out = Vec::new();
        let mut all_input = std::io::Cursor::new(b"all\na\n".to_vec());
        review_flow(&db, device, &["1".to_string()], &mut all_input, &mut out)
            .await
            .expect("整卷重练失败");
        let all_out = String::from_utf8(out).expect("输出不是 UTF-8");
        assert!(all_out.contains("全部错题"), "(all_out)");
        assert!(all_out.contains("练习完成"), "{all_out}");

        let session_after = session_of(&db, &session.id).await;
        assert_eq!(session_after.status, "finished");
        assert!(session_after.finished_at.is_some());
        assert_eq!(session_after.cursor, 4);
        assert_eq!(session_after.answered_count, 3, "q1 错 + q3/q4 对，q2 跳过");
        assert_eq!(session_after.correct_count, 2);
        let attempts = attempts_of(&db, &session_after.id).await;
        assert_eq!(attempts.len(), 3);
        assert_eq!(attempts[1].seq, Some(3));
        assert_eq!(attempts[2].seq, Some(4));

        // 答对不进复习调度：review_item 仍是 1 条
        assert_eq!(count_papers_of(&db, "review_item").await, 1);

        // ---- 放弃：新开一卷，立即 q，然后 resume <序号> drop ----
        let mut input = std::io::Cursor::new(b"q\n".to_vec());
        let mut out = Vec::new();
        start_flow(&db, device, &["卷B".to_string()], &mut input, &mut out)
            .await
            .expect("开第二卷失败");
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("已保存进度（第 0/2 题）"));

        // 混一个练习会话，验证 resume 列表会跳过它
        db.client()
            .query(
                "CREATE practice_session CONTENT {
                    mode: 'practice', status: 'active', module: '常识判断',
                    order_mode: 'random', weighted: true, question_count: 1,
                    questions: $qs, cursor: 0, answered_count: 0, correct_count: 0,
                    started_at: time::now(), elapsed_ms: 0, device_id: $d,
                    created_at: time::now(), updated_at: time::now()
                 }",
            )
            .bind(("qs", vec![q1.clone()]))
            .bind(("d", device.to_string()))
            .await
            .expect("写练习会话失败")
            .check()
            .expect("写练习会话失败");

        let mut out = Vec::new();
        resume_flow(&db, device, &[], &mut no_input, &mut out)
            .await
            .expect("resume 列表失败");
        let text = String::from_utf8(out).expect("输出不是 UTF-8");
        assert!(text.contains("可续的套卷会话（1 个）"), "{text}");
        assert!(
            text.contains("（另有 1 个未完成的练习 / 复习会话，不支持续刷）"),
            "{text}"
        );

        let mut out = Vec::new();
        resume_flow(
            &db,
            device,
            &["1".to_string(), "drop".to_string()],
            &mut no_input,
            &mut out,
        )
        .await
        .expect("放弃失败");
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("已放弃会话：卷B《行测》题"));

        let abandoned: Vec<SessionCheck> = db
            .client()
            .query("SELECT * FROM practice_session WHERE status = 'abandoned'")
            .await
            .expect("读会话失败")
            .take(0)
            .expect("读会话失败");
        assert_eq!(abandoned.len(), 1);
        assert!(abandoned[0].finished_at.is_some());

        let mut out = Vec::new();
        resume_flow(&db, device, &[], &mut no_input, &mut out)
            .await
            .expect("resume 列表失败");
        let text = String::from_utf8(out).expect("输出不是 UTF-8");
        assert!(text.contains("没有可续的会话。"), "{text}");
        assert!(
            text.contains("（另有 1 个未完成的练习 / 复习会话，不支持续刷）"),
            "{text}"
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn eof_saves_progress_and_missing_questions_are_skipped() {
        let (db, dir) = test_db("skip").await;
        let device = "test-device";
        seed(&db, "s1", "常识判断", vec![source(2023, "选调", "卷C", 1)]).await;
        let q2 = seed(&db, "s2", "数量关系", vec![source(2023, "选调", "卷C", 2)]).await;

        let mut out = Vec::new();
        generate_flow(&db, &[], &mut out).await.expect("generate 失败");
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("已生成/更新 1 份卷"));

        // EOF（管道关闭 / Ctrl-D）等价于 q：会话保持 active，cursor 不动
        let mut input = std::io::empty();
        let mut out = Vec::new();
        start_flow(&db, device, &["1".to_string()], &mut input, &mut out)
            .await
            .expect("开卷失败");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("已保存进度（第 0/2 题）"), "{text}");
        let sessions: Vec<SessionCheck> = db
            .client()
            .query("SELECT * FROM practice_session")
            .await
            .expect("读会话失败")
            .take(0)
            .expect("读会话失败");
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.status, "active");
        assert_eq!(session.cursor, 0);
        assert!(attempts_of(&db, &session.id).await.is_empty());

        // 快照里的题被删掉：加载失败就跳过并推进 cursor（防御性路径）
        db.client()
            .query("DELETE type::record('question', 's1')")
            .await
            .expect("删题失败")
            .check()
            .expect("删题失败");
        let mut input = std::io::Cursor::new(b"a\n".to_vec());
        let mut out = Vec::new();
        resume_flow(&db, device, &["1".to_string()], &mut input, &mut out)
            .await
            .expect("续刷失败");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("（题目 question:s1 加载失败，跳过）"), "{text}");
        assert!(text.contains("交卷报告 · 卷C"), "{text}");

        let after = session_of(&db, &session.id).await;
        assert_eq!(after.status, "finished");
        assert_eq!(after.cursor, 2);
        assert_eq!(after.answered_count, 1);
        assert_eq!(after.correct_count, 1);
        let attempts = attempts_of(&db, &after.id).await;
        assert_eq!(attempts.len(), 1);
        assert_eq!(rid_key(&attempts[0].question), rid_key(&q2));
        assert_eq!(attempts[0].seq, Some(2), "题号按卷内位置，不随跳过漂移");

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 任意表的行数（体检用）。
    async fn count_papers_of(db: &Db, table: &str) -> i64 {
        let rows: Vec<CountRow> = db
            .client()
            .query(format!("SELECT count() AS total FROM {table} GROUP ALL"))
            .await
            .expect("计数失败")
            .take(0)
            .expect("计数失败");
        rows.into_iter().next().map(|row| row.total).unwrap_or(0)
    }
}
