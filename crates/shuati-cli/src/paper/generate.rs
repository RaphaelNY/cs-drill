//! 套卷生成：把题库 `question.sources` 按 `(year, region, paper)` 归卷，再幂等 UPSERT
//! 成 `exam_paper`（`papers build`）。
//!
//! 聚合与指纹都是**纯函数**（`aggregate` / [`content_hash`] / [`order_questions`]），
//! 不碰数据库，可以直接单测。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;

use anyhow::{Context, Result};
use shuati_core::model::Source;
use surrealdb::types::{RecordId, SurrealValue};

use super::{duration_min, thousands};
use crate::db::{rid_key, Db};

/// 卷的来源标记（行测真题）。
pub(super) const ORIGIN: &str = "xingcezhenti";
/// 一次多语句 UPSERT 的卷数上限：515 卷分 26 批，单请求体量可控。
const UPSERT_BATCH: usize = 20;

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

/// `SELECT id, module, sources FROM question` 的一行。
#[derive(Debug, Clone, SurrealValue)]
pub(super) struct QuestionRow {
    pub(super) id: RecordId,
    pub(super) module: String,
    pub(super) sources: Vec<Source>,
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
pub(super) fn aggregate(rows: &[QuestionRow]) -> Vec<PaperSpec> {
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

pub(super) async fn count_papers(db: &Db) -> Result<i64> {
    let rows: Vec<CountRow> = db
        .client()
        .query("SELECT count() AS total FROM exam_paper GROUP ALL")
        .await?
        .take(0)?;
    Ok(rows.into_iter().next().map(|row| row.total).unwrap_or(0))
}

#[derive(Debug, SurrealValue)]
pub(super) struct CountRow {
    pub(super) total: i64,
}
