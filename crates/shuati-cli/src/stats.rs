//! `stats` 面板：题库、作答、复习、错题本、套卷、连续天数一次看全。
//!
//! ## 各区块口径
//!
//! - **题库**：`Db::module_counts()`（`GROUP BY module`，同表聚合）给出「模块 → 题量」，
//!   总题量取各模块之和；模块顺序沿用该查询的 `ORDER BY module`。
//! - **作答**：近 24 小时 = `answered_at >= now - 24h`；近 7 日 = `answered_at >= now - 7d`。
//!   两个都是**滚动窗口**而不是自然日（「近 24 小时」沿用 M2 起就有的口径）。正确率见
//!   [`fmt_ratio`]：分母为 0 时给 `0/0（—）`，不把「没作答」说成 0%。
//! - **复习面板**：到期 = `state ∉ {graduated, suspended}` 且 `due_at <= now`，与
//!   [`crate::review::due_count`] 同一口径（那边在库侧 `GROUP ALL` 计数，这里把 `review_item`
//!   拉回本地过同一个谓词；集成测试 `flow_matches_review_due_count_on_embedded_db` 把两个
//!   数字对齐）。四档状态按 `state` 精确相等计条数；平均 `ease` 是**全部** `review_item`
//!   的算术平均（毕业 / 挂起也计入），保留两位小数；累计答错 = `wrong_count` 求和。
//! - **错题本**：`wrong_count > 0` 的 `review_item` 条数（这里是「错过的题有几道」，所以
//!   不像 `Db::wrongbook` 那样过滤 `suspended`）；top1 模块是这些题按 `question.module`
//!   计数后最大的那个，计数并列时取模块名字典序最小的，保证同一份数据每次输出一致。
//! - **套卷**：`practice_session` 里 `mode = 'paper' AND status = 'finished'` 的份数；累计作答 /
//!   正确取这些会话交卷时回填的 `answered_count` / `correct_count`（负数按 0 计）。
//!   `active` / `abandoned` 的套卷不计入，它们还没交卷。
//! - **连续刷题**：`attempt.answered_at` 取近 [`FETCH_DAYS`] 天，按**本地时区**折算成
//!   `YYYY-MM-DD` 去重，交给 [`streak_days`]。判据是「以 today 或 today-1 结尾」：今天还没刷
//!   但昨天刷了，连续天数照常延续；今天、昨天都没刷就是 0。未来日期不参与（时钟偏差写进来的
//!   脏数据不会把连续天数拉长）。
//!
//! ## 为什么不用跨表 GROUP BY
//!
//! `attempt` / `review_item` 只存 `question` 记录 id，模块名在 `question.module` 上。
//! 4.0.1 下 `SELECT question.module ... FROM attempt GROUP BY question.module` 这类跨表聚合
//! 不稳，所以照 `paper.rs` 的两步法：先查 `attempt`（近 90 天的 `question / correct /
//! answered_at`）与 `review_item`（`question / state / ease / wrong_count / due_at`），
//! 需要模块时再把两边用到的题目 id 合起来，一次
//! `SELECT id, module FROM question WHERE id IN $ids` 补齐，最后全部在本地聚合。
//! 个人使用量级（90 天窗口最多几千行）下，这点带宽换来的确定性远大于代价。
//!
//! ## 空表不能崩
//!
//! 本文件**没有** `GROUP ALL`：所有统计都取回行、在本地数，空表就是空 `Vec`，天然按 0 处理
//! （规避「`GROUP ALL` 在空表返回空数组而不是一行 0」这个已知坑）。总题量那一路走
//! `Db::module_counts()` 的 `GROUP BY`，空表同样返回空数组，于是总题量 0、模块数 0。
//! [`flow`] 对每个区块都写了空数据文案，空库只是数字为 0，不会 panic。
//!
//! ## 为什么自己写千分位
//!
//! `ui.rs` 没有千分位格式化，`paper.rs` 里的 `thousands` 是私有的且本期不允许改其他文件，
//! 所以这两处只能各自留一份；语义与 `paper.rs` 那份一致（三位一组，负数保留符号）。
//!
//! ## 分层
//!
//! 纯逻辑（[`streak_days`] / [`fmt_ratio`] / 日期折算 / 各区块聚合）不碰数据库，可穷举单测；
//! 库查询拆成 `*_on(client: &Surreal<Any>)` 私有薄层；[`flow`] 只负责取数 + 打印。

use crate::db::{rid_key, Db, ModuleCount};
use crate::ui::{self, display_width, pad_display};
use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone, Utc, Weekday};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use surrealdb::engine::any::Any;
use surrealdb::types::{Datetime, RecordId, SurrealValue};
use surrealdb::Surreal;

/// 连续刷题往回看多少天（作答数据一次也只取这么长）。
/// 取作答的时间窗口：要盖住连续天数（90）与月度趋势（6 个月）
const FETCH_DAYS: i64 = 200;
/// 月度趋势覆盖的月数（含当月）
const MONTHS: usize = 6;
/// 趋势火花线覆盖的天数
const TREND_DAYS: i64 = 7;
/// 「近 24 小时」的窗口长度。
const DAY_HOURS: i64 = 24;
/// 「近 7 日」的窗口长度。
const WEEK_DAYS: i64 = 7;
/// 日期串格式：库里的时区折算与 [`streak_days`] 的入参约定都用它。
const DATE_FMT: &str = "%Y-%m-%d";

// ============================================================
// 纯逻辑（无 DB，必须可单测）
// ============================================================

/// 连续刷题天数：`dates` 形如 `2026-11-30`，返回以 `today` 或 `today-1` 结尾的连续天数。
///
/// 判据是「今天刷了就从今天数，今天没刷但昨天刷了就从昨天数」。于是：今天没刷但昨天刷了
/// 仍算连续（还没断），今天、昨天都没刷就是 0。无法解析的日期与未来日期直接略过
/// （未来日期不会把连续段拉长）。
pub fn streak_days(dates: &[String], today: &str) -> i64 {
    let Ok(today) = NaiveDate::parse_from_str(today.trim(), DATE_FMT) else {
        return 0;
    };
    let days: BTreeSet<NaiveDate> = dates
        .iter()
        .filter_map(|raw| NaiveDate::parse_from_str(raw.trim(), DATE_FMT).ok())
        .collect();

    // 锚点：今天在 → 从今天数；否则今天-1 在 → 从昨天数；都没有 → 断在 0。
    let anchor = if days.contains(&today) {
        today
    } else {
        match today.pred_opt() {
            Some(yesterday) if days.contains(&yesterday) => yesterday,
            _ => return 0,
        }
    };

    let mut count = 0;
    let mut cursor = Some(anchor);
    while let Some(day) = cursor {
        if !days.contains(&day) {
            break;
        }
        count += 1;
        cursor = day.pred_opt();
    }
    count
}

/// 作答比率的统一文本：`42/50（84.0%）`；分母为 0（或负数）时给 `0/0（—）`。
///
/// 「还没作答」和「作答了但全错」是两件事，所以零分母不打印 0%。
pub fn fmt_ratio(part: i64, total: i64) -> String {
    if total <= 0 {
        return "0/0（—）".to_string();
    }
    let percent = part as f64 / total as f64 * 100.0;
    format!("{part}/{total}（{percent:.1}%）")
}

/// 把 UTC 时间戳按给定时区折算成 `YYYY-MM-DD`，去重后按日期升序返回。
///
/// 时区是入参而不是硬编码 `Local`：跨日边界（东八区的 16:30Z 已经是次日）才测得出对错。
/// 日期串是定宽 ASCII，字典序即时间序，所以 `BTreeSet<String>` 排出来就是时间顺序。
fn fold_local_dates<Tz>(stamps: &[DateTime<Utc>], tz: &Tz) -> Vec<String>
where
    Tz: TimeZone,
    Tz::Offset: std::fmt::Display,
{
    let mut days: BTreeSet<String> = BTreeSet::new();
    for stamp in stamps {
        days.insert(stamp.with_timezone(tz).format(DATE_FMT).to_string());
    }
    days.into_iter().collect()
}

/// 本地时区的今天（`YYYY-MM-DD`），与 [`fold_local_dates`] 用的时区保持一致。
fn local_today() -> String {
    Local::now().format(DATE_FMT).to_string()
}

/// 近 [`FETCH_DAYS`] 天作答的连续天数。
fn streak_of(attempts: &[AttemptRow], today: &str) -> i64 {
    let stamps: Vec<DateTime<Utc>> = attempts.iter().map(|row| row.answered_at.into()).collect();
    streak_days(&fold_local_dates(&stamps, &Local), today)
}

/// 千分位：`28665` → `28,665`。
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

// ============================================================
// 聚合（纯函数，便于单测）
// ============================================================

/// 两个作答窗口的本地聚合结果，外加近 7 日出现过的题（用于模块覆盖）。
#[derive(Debug, Clone, Default, PartialEq)]
struct AttemptStats {
    day_total: i64,
    day_right: i64,
    week_total: i64,
    week_right: i64,
    week_questions: Vec<RecordId>,
}

/// 题库的含图/无图分布（终端渲染不了图，随机模式默认跳过含图题）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ImageCounts {
    with_images: i64,
    without_images: i64,
}

/// 近 24 小时 / 近 7 日两个窗口的题量与正确数。
fn window_stats(attempts: &[AttemptRow], now: DateTime<Utc>) -> AttemptStats {
    let day_since = now - Duration::hours(DAY_HOURS);
    let week_since = now - Duration::days(WEEK_DAYS);
    let mut stats = AttemptStats::default();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for row in attempts {
        let at: DateTime<Utc> = row.answered_at.into();
        if at >= week_since {
            stats.week_total += 1;
            if row.correct {
                stats.week_right += 1;
            }
            // 同一题答多次只算一个模块覆盖，按首次出现顺序留 id。
            if seen.insert(rid_key(&row.question)) {
                stats.week_questions.push(row.question.clone());
            }
        }
        if at >= day_since {
            stats.day_total += 1;
            if row.correct {
                stats.day_right += 1;
            }
        }
    }
    stats
}

/// `review_item` 的本地聚合结果（到期口径见模块文档）。
#[derive(Debug, Clone, Default, PartialEq)]
struct ReviewPanel {
    total: i64,
    due: i64,
    learning: i64,
    review: i64,
    graduated: i64,
    suspended: i64,
    ease_sum: f64,
    wrong_sum: i64,
    wrong_questions: Vec<RecordId>,
}

impl ReviewPanel {
    fn from_rows(rows: &[ReviewRow], now: DateTime<Utc>) -> Self {
        let mut panel = ReviewPanel::default();
        for row in rows {
            panel.total += 1;
            panel.ease_sum += row.ease;
            panel.wrong_sum += row.wrong_count;
            if row.wrong_count > 0 {
                panel.wrong_questions.push(row.question.clone());
            }
            match row.state.as_str() {
                "learning" => panel.learning += 1,
                "review" => panel.review += 1,
                "graduated" => panel.graduated += 1,
                "suspended" => panel.suspended += 1,
                _ => {}
            }
            let due_at: DateTime<Utc> = row.due_at.into();
            if row.state != "graduated" && row.state != "suspended" && due_at <= now {
                panel.due += 1;
            }
        }
        panel
    }

    /// 平均 ease；没有条目时 `None`（展示成 `—`，不假装 0.00）。
    fn avg_ease(&self) -> Option<f64> {
        if self.total > 0 {
            Some(self.ease_sum / self.total as f64)
        } else {
            None
        }
    }
}

/// 平均 ease 的展示：两位小数；没有条目时 `—`。
fn fmt_ease(value: Option<f64>) -> String {
    match value {
        Some(ease) => format!("{ease:.2}"),
        None => "—".to_string(),
    }
}

/// 已交卷套卷的合计。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PaperTotals {
    count: i64,
    answered: i64,
    correct: i64,
}

/// 交卷会话的累计：份数 + 作答数 + 正确数（会话计数为负时按 0 计）。
fn paper_totals(rows: &[PaperRow]) -> PaperTotals {
    let mut totals = PaperTotals::default();
    for row in rows {
        totals.count += 1;
        totals.answered += row.answered_count.max(0);
        totals.correct += row.correct_count.max(0);
    }
    totals
}

/// 错题里最集中的模块：按题数降序，并列取模块名字典序最小的。
/// 错题按模块计数，返回 `(模块, 题数)`——按题数降序、同数按模块名升序（确定性）
fn wrong_by_module(
    wrong_questions: &[RecordId],
    modules: &BTreeMap<String, String>,
) -> Vec<(String, i64)> {
    let mut counts: BTreeMap<&str, i64> = BTreeMap::new();
    for question in wrong_questions {
        if let Some(module) = modules.get(&rid_key(question)) {
            *counts.entry(module.as_str()).or_insert(0) += 1;
        }
    }
    let mut rows: Vec<(String, i64)> = counts
        .into_iter()
        .map(|(m, n)| (m.to_string(), n))
        .collect();
    // 同题数时按模块名码位排序（确定性；不引入排序 locale 依赖）
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    rows
}

fn top_module(
    wrong_questions: &[RecordId],
    modules: &BTreeMap<String, String>,
) -> Option<(String, i64)> {
    let mut counts: BTreeMap<&str, i64> = BTreeMap::new();
    for question in wrong_questions {
        if let Some(module) = modules.get(&rid_key(question)) {
            *counts.entry(module.as_str()).or_insert(0) += 1;
        }
    }
    counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))
        .map(|(module, count)| (module.to_string(), count))
}

/// 这些题分布在多少个模块上（查不到模块的题略过）。
fn distinct_module_count(questions: &[RecordId], modules: &BTreeMap<String, String>) -> usize {
    questions
        .iter()
        .filter_map(|question| modules.get(&rid_key(question)))
        .collect::<BTreeSet<&String>>()
        .len()
}

// ============================================================
// 库行结构 + 查询薄层
// ============================================================

/// `SELECT question, correct, answered_at FROM attempt WHERE answered_at >= $since`
#[derive(Debug, SurrealValue)]
struct AttemptRow {
    question: RecordId,
    correct: bool,
    answered_at: Datetime,
}

/// `SELECT question, state, ease, wrong_count, due_at FROM review_item`
#[derive(Debug, SurrealValue)]
struct ReviewRow {
    question: RecordId,
    state: String,
    ease: f64,
    wrong_count: i64,
    due_at: Datetime,
}

/// `SELECT answered_count, correct_count FROM practice_session WHERE mode='paper' ...`
#[derive(Debug, SurrealValue)]
struct PaperRow {
    answered_count: i64,
    correct_count: i64,
}

/// `SELECT id, module FROM question WHERE id IN $ids`
#[derive(Debug, SurrealValue)]
struct ModuleRow {
    id: RecordId,
    module: String,
}

/// 近 [`FETCH_DAYS`] 天的作答（窗口统计、连续天数、月度趋势都从这一份数据里数出来）。
async fn fetch_attempts_on(client: &Surreal<Any>, since: Datetime) -> Result<Vec<AttemptRow>> {
    client
        .query(
            "SELECT question, correct, answered_at FROM attempt \
             WHERE answered_at >= $since ORDER BY answered_at",
        )
        .bind(("since", since))
        .await
        .context("读取作答记录失败")?
        .take(0)
        .context("解析作答记录失败（question / correct / answered_at 结构异常）")
}

/// 全部复习条目（条数对个人使用量级不构成压力，聚合在本地做）。
async fn fetch_review_rows_on(client: &Surreal<Any>) -> Result<Vec<ReviewRow>> {
    client
        .query("SELECT question, state, ease, wrong_count, due_at FROM review_item")
        .await
        .context("读取复习条目失败")?
        .take(0)
        .context("解析复习条目失败（question / state / ease / wrong_count / due_at 结构异常）")
}

/// 已交卷的套卷会话，只取交卷时回填的两个计数。
async fn fetch_image_counts_on(client: &Surreal<Any>) -> Result<ImageCounts> {
    #[derive(Debug, SurrealValue)]
    struct Row {
        with_images: i64,
        total: i64,
    }
    let rows: Vec<Row> = client
        .query(
            "SELECT count() AS total, count(array::len(images) > 0) AS with_images \
             FROM question GROUP ALL",
        )
        .await
        .context("读取含图题量失败")?
        .take(0)
        .context("解析含图题量失败")?;
    Ok(rows
        .into_iter()
        .next()
        .map(|row| ImageCounts {
            with_images: row.with_images,
            without_images: row.total - row.with_images,
        })
        .unwrap_or_default())
}

async fn fetch_finished_papers_on(client: &Surreal<Any>) -> Result<Vec<PaperRow>> {
    client
        .query(
            "SELECT answered_count, correct_count FROM practice_session \
             WHERE mode = 'paper' AND status = 'finished'",
        )
        .await
        .context("读取已交卷套卷失败")?
        .take(0)
        .context("解析已交卷套卷失败（answered_count / correct_count 结构异常）")
}

/// 按题目 id 批量补模块：`question:abc` → 模块名。空 id 列表直接返回，不发空查询。
async fn fetch_modules_on(
    client: &Surreal<Any>,
    questions: &[RecordId],
) -> Result<BTreeMap<String, String>> {
    if questions.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows: Vec<ModuleRow> = client
        .query("SELECT id, module FROM question WHERE id IN $ids")
        .bind(("ids", questions.to_vec()))
        .await
        .context("读取题目模块失败")?
        .take(0)
        .context("解析题目模块失败（id / module 结构异常）")?;
    Ok(rows
        .into_iter()
        .map(|row| (rid_key(&row.id), row.module))
        .collect())
}

// ============================================================
// `stats`
// ============================================================

/// `stats`：取数 + 打印。子参数目前忽略（保留 `args`，将来加 `--json` 之类不用改签名）。
pub async fn flow(db: &Db, args: &[String], out: &mut impl Write) -> anyhow::Result<()> {
    let _ = args;
    // 题库走 db.rs 里现成的同表聚合，不再照抄一份等价的 SurrealQL。
    let bank = db.module_counts().await.context("读取模块题量失败")?;
    flow_on(db.client(), &bank, out).await
}

/// [`flow`] 的可单测内核：`bank` 由调用方传入（即 `Db::module_counts()` 的结果）。
async fn flow_on(client: &Surreal<Any>, bank: &[ModuleCount], out: &mut impl Write) -> Result<()> {
    let now = Utc::now();
    let since = Datetime::from(now - Duration::days(FETCH_DAYS));

    let attempts = fetch_attempts_on(client, since).await?;
    let reviews = fetch_review_rows_on(client).await?;
    let papers = fetch_finished_papers_on(client).await?;
    let images = fetch_image_counts_on(client).await?;

    let stats = window_stats(&attempts, now);
    let panel = ReviewPanel::from_rows(&reviews, now);
    let totals = paper_totals(&papers);

    // 两步法补模块：作答（近 7 日）与错题本的题目 id 合成一次查询。
    let mut questions = stats.week_questions.clone();
    questions.extend(panel.wrong_questions.iter().cloned());
    let modules = fetch_modules_on(client, &questions).await?;

    let coverage = distinct_module_count(&stats.week_questions, &modules);
    let top = top_module(&panel.wrong_questions, &modules);
    let streak = streak_of(&attempts, &local_today());

    write_bank(out, bank, images)?;
    write_attempts(out, &stats, coverage)?;
    write_review(out, &panel)?;
    let wrong_modules = wrong_by_module(&panel.wrong_questions, &modules);
    write_wrongbook(out, &panel, top.as_ref(), &wrong_modules)?;
    write_papers(out, &totals)?;
    write_streak(out, streak)?;
    write_trend(out, &attempts, &local_today())?;
    write_months(out, &monthly_buckets(&attempts, &local_today(), MONTHS))?;
    // 热力表需要"所有作答题的模块"，单独补一次映射（月度趋势只用题量，不需要模块）
    let heat_ids: Vec<RecordId> = attempts.iter().map(|a| a.question.clone()).collect();
    if !heat_ids.is_empty() {
        let heat_modules = fetch_modules_on(client, &heat_ids).await?;
        let rows = heat_rows(&attempts, &heat_modules, &local_today(), MONTHS);
        let labels = month_labels(&local_today(), MONTHS);
        write_heat(out, &rows, &labels)?;
    }
    write_hint(out, panel.due)?;
    Ok(())
}

// ============================================================
// 全屏首页（`shuati` 无参数进入）
// ============================================================

/// 首页一屏需要的全部数据。字段单位统一是「条 / 题 / 天 / 毫秒」，渲染层只管排版。
#[derive(Debug, Clone, Default)]
pub struct HomeData {
    /// 题库：总题量、模块数、含图题量
    pub bank_total: i64,
    pub module_count: usize,
    pub image_total: i64,
    /// 近 24 小时
    pub today_answered: i64,
    pub today_correct: i64,
    /// 近 7 日
    pub week_answered: i64,
    pub week_correct: i64,
    /// 复习：到期条目，以及其中「今天零点前就已过期」的条数
    pub due: i64,
    pub overdue: i64,
    /// 错题本：条数 + 最集中的模块（题数并列时取模块名字典序最小）
    pub wrong_total: i64,
    pub wrong_top: Option<(String, i64)>,
    /// 连续刷题天数
    pub streak: i64,
    /// 模块明细（题量 + 近 30 日作答与正确数），顺序沿用 `module_counts()` 的 ORDER BY
    pub modules: Vec<ModuleStat>,
    /// 近 7 个自然日题量（旧 → 新，最后一条是今天）
    pub week_days: Vec<DayCount>,
    /// 最近一条可续的套卷会话
    pub resume: Option<ResumeInfo>,
    /// 本屏取数耗时
    pub elapsed_ms: u64,
}

/// 一个模块的首页明细。
#[derive(Debug, Clone, Default)]
pub struct ModuleStat {
    pub module: String,
    pub total: i64,
    /// 近 [`MODULE_WINDOW_DAYS`] 日的作答 / 正确数
    pub answered: i64,
    pub correct: i64,
}

/// 近 7 日里的一天。
#[derive(Debug, Clone, Default)]
pub struct DayCount {
    pub label: String,
    pub count: i64,
}

/// 可续的套卷会话（`resume` 命令看到的第一条）。
#[derive(Debug, Clone, Default)]
pub struct ResumeInfo {
    pub title: String,
    pub cursor: i64,
    pub total: i64,
    pub elapsed_secs: u64,
}

impl HomeData {
    /// 近 24 小时正确率（0–100）；没作答时给 0。
    pub fn today_pct(&self) -> f64 {
        ui::pct(self.today_correct, self.today_answered)
    }

    /// 近 7 日正确率（0–100）；没作答时给 0。
    pub fn week_pct(&self) -> f64 {
        ui::pct(self.week_correct, self.week_answered)
    }
}

/// 模块正确率的统计窗口（天）。
const MODULE_WINDOW_DAYS: i64 = 30;

/// `SELECT title, cursor, questions, elapsed_ms FROM practice_session WHERE status='active' AND mode='paper'`
#[derive(Debug, SurrealValue)]
struct ActivePaperRow {
    title: Option<String>,
    cursor: i64,
    questions: Vec<RecordId>,
    elapsed_ms: i64,
}

/// 取一屏首页数据：并发发出所有查询，聚合留给本地。
///
/// 与 [`flow`] 同一套取数口径（复用同一个 `fetch_*_on`），区别只在于这里是
/// **并发** 且只返回数据结构，不写任何字节。
pub async fn home_data(db: &Db) -> Result<HomeData> {
    let started = std::time::Instant::now();
    let now = Utc::now();
    let since = Datetime::from(now - Duration::days(FETCH_DAYS));
    let client = db.client();

    let (bank, attempts, reviews, images, resume) = tokio::join!(
        db.module_counts(),
        fetch_attempts_on(client, since),
        fetch_review_rows_on(client),
        fetch_image_counts_on(client),
        fetch_resume_on(client),
    );

    let bank = bank.context("读取模块题量失败")?;
    let attempts = attempts?;
    let reviews = reviews?;
    let images = images?;
    let resume = resume?;

    let stats = window_stats(&attempts, now);
    let panel = ReviewPanel::from_rows(&reviews, now);

    // 两步法补模块：作答过的题 + 错题本的题合成一次查询（与 `flow_on` 同法）。
    let mut question_ids = stats.week_questions.clone();
    question_ids.extend(panel.wrong_questions.iter().cloned());
    let modules = fetch_modules_on(client, &question_ids).await?;

    let mut all_attempt_ids: Vec<RecordId> = attempts.iter().map(|a| a.question.clone()).collect();
    all_attempt_ids.extend(panel.wrong_questions.iter().cloned());
    let all_modules = fetch_modules_on(client, &all_attempt_ids).await?;

    let cutoff = local_day_start_utc(now);
    let overdue = reviews
        .iter()
        .filter(|row| row.state != "graduated" && row.state != "suspended")
        .filter(|row| {
            let due_at: DateTime<Utc> = row.due_at.into();
            due_at < cutoff
        })
        .count() as i64;

    let bank_total = bank.iter().map(|m| m.total).sum();
    let wrong_top = top_module(&panel.wrong_questions, &modules);

    Ok(HomeData {
        bank_total,
        module_count: bank.len(),
        image_total: images.with_images,
        today_answered: stats.day_total,
        today_correct: stats.day_right,
        week_answered: stats.week_total,
        week_correct: stats.week_right,
        due: panel.due,
        overdue,
        wrong_total: panel.wrong_questions.len() as i64,
        wrong_top,
        streak: streak_of(&attempts, &local_today()),
        modules: module_stats(&bank, &attempts, &all_modules, now),
        week_days: last_days(&attempts, now, 7),
        resume,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// 最近一条可续的套卷会话；没有就 `None`。
async fn fetch_resume_on(client: &Surreal<Any>) -> Result<Option<ResumeInfo>> {
    let rows: Vec<ActivePaperRow> = client
        .query(
            "SELECT title, cursor, questions, elapsed_ms FROM practice_session \
             WHERE status = 'active' AND mode = 'paper' \
             ORDER BY started_at DESC LIMIT 1",
        )
        .await
        .context("读取可续套卷失败")?
        .take(0)
        .context("解析可续套卷失败（cursor / questions / elapsed_ms 结构异常）")?;
    Ok(rows.into_iter().next().map(|row| {
        let total = row.questions.len() as i64;
        ResumeInfo {
            title: row.title.unwrap_or_else(|| "（未命名套卷）".to_string()),
            cursor: row.cursor.clamp(0, total.max(0)),
            total,
            elapsed_secs: (row.elapsed_ms.max(0) / 1000) as u64,
        }
    }))
}

/// 本地时区「今天零点」对应的 UTC 时刻；折算失败时退回 `now`。
fn local_day_start_utc(now: DateTime<Utc>) -> DateTime<Utc> {
    let local = now.with_timezone(&Local);
    let Some(start) = local.date_naive().and_hms_opt(0, 0, 0) else {
        return now;
    };
    Local
        .from_local_datetime(&start)
        .earliest()
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or(now)
}

/// 近 `days` 个自然日的题量（旧 → 新），标签是 `周一`…`周日`。
fn last_days(attempts: &[AttemptRow], now: DateTime<Utc>, days: usize) -> Vec<DayCount> {
    let today = now.with_timezone(&Local).date_naive();
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    for row in attempts {
        let at: DateTime<Utc> = row.answered_at.into();
        let key = at.with_timezone(&Local).format(DATE_FMT).to_string();
        *counts.entry(key).or_insert(0) += 1;
    }
    (0..days)
        .rev()
        .map(|back| {
            let date = today - Duration::days(back as i64);
            let label = format!("周{}", weekday_cn(date.weekday()));
            let count = counts
                .get(&date.format(DATE_FMT).to_string())
                .copied()
                .unwrap_or(0);
            DayCount { label, count }
        })
        .collect()
}

/// 周一 → `一` … 周日 → `日`。
fn weekday_cn(day: Weekday) -> &'static str {
    use Weekday::*;
    match day {
        Mon => "一",
        Tue => "二",
        Wed => "三",
        Thu => "四",
        Fri => "五",
        Sat => "六",
        Sun => "日",
    }
}

/// 每个模块的题量 + 近 [`MODULE_WINDOW_DAYS`] 日作答/正确数（顺序沿用 `bank`）。
fn module_stats(
    bank: &[ModuleCount],
    attempts: &[AttemptRow],
    modules: &BTreeMap<String, String>,
    now: DateTime<Utc>,
) -> Vec<ModuleStat> {
    let since = now - Duration::days(MODULE_WINDOW_DAYS);
    let mut agg: BTreeMap<&str, (i64, i64)> = BTreeMap::new();
    for row in attempts {
        let at: DateTime<Utc> = row.answered_at.into();
        if at < since {
            continue;
        }
        let Some(module) = modules.get(&rid_key(&row.question)) else {
            continue;
        };
        let entry = agg.entry(module.as_str()).or_insert((0, 0));
        entry.0 += 1;
        if row.correct {
            entry.1 += 1;
        }
    }
    bank.iter()
        .map(|row| {
            let (answered, correct) = agg.get(row.module.as_str()).copied().unwrap_or((0, 0));
            ModuleStat {
                module: row.module.clone(),
                total: row.total,
                answered,
                correct,
            }
        })
        .collect()
}

// ============================================================
// 打印
// ============================================================

/// 区块标题（前面空一行，方便在 REPL 里跟别的命令输出分开）。
fn section(out: &mut impl Write, title: &str) -> std::io::Result<()> {
    ui::section(out, title)
}

/// 热力表的一格：0 题用 `·`，其余按最热值四等分取 `░▒▓█`
fn heat_cell(count: i64, max: i64) -> char {
    if count <= 0 || max <= 0 {
        return '·';
    }
    let ratio = count as f64 / max as f64;
    if ratio >= 0.75 {
        '█'
    } else if ratio >= 0.5 {
        '▓'
    } else if ratio >= 0.25 {
        '▒'
    } else {
        '░'
    }
}

/// 模块 × 月份 的作答量矩阵：`Vec<(模块, 每月题量)>`，按总题量降序、模块名升序兜底。
fn heat_rows(
    attempts: &[AttemptRow],
    modules: &BTreeMap<String, String>,
    today: &str,
    months: usize,
) -> Vec<(String, Vec<i64>)> {
    let base = match NaiveDate::parse_from_str(today, "%Y-%m-%d") {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let mut labels: Vec<String> = Vec::with_capacity(months);
    for back in (0..months).rev() {
        let (y, m) = shift_month(base.year(), base.month(), -(back as i32));
        labels.push(format!("{y:04}-{m:02}"));
    }
    let mut table: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    for row in attempts {
        let Some(module) = modules.get(&rid_key(&row.question)) else {
            continue;
        };
        let at: DateTime<Utc> = row.answered_at.into();
        let local = at.with_timezone(&Local);
        let label = format!("{:04}-{:02}", local.year(), local.month());
        let Some(idx) = labels.iter().position(|l| *l == label) else {
            continue;
        };
        let slot = table.entry(module.clone()).or_insert_with(|| vec![0; months]);
        slot[idx] += 1;
    }
    let mut rows: Vec<(String, Vec<i64>)> = table.into_iter().collect();
    rows.sort_by(|a, b| {
        b.1.iter()
            .sum::<i64>()
            .cmp(&a.1.iter().sum::<i64>())
            .then_with(|| a.0.cmp(&b.0))
    });
    rows
}

/// 一个月桶：`label` 形如 `2026-06`
#[derive(Debug, Clone, PartialEq, Eq)]
struct MonthBucket {
    label: String,
    total: i64,
    correct: i64,
}

/// 近 `months` 个月（含当月）的作答量，按时间升序；当月按 `today` 对齐。
fn monthly_buckets(attempts: &[AttemptRow], today: &str, months: usize) -> Vec<MonthBucket> {
    if NaiveDate::parse_from_str(today, "%Y-%m-%d").is_err() {
        return Vec::new();
    }
    let labels = month_labels(today, months);
    let mut buckets: Vec<MonthBucket> = labels
        .into_iter()
        .map(|label| MonthBucket {
            label,
            total: 0,
            correct: 0,
        })
        .collect();
    for row in attempts {
        let at: DateTime<Utc> = row.answered_at.into();
        let local = at.with_timezone(&Local);
        let label = format!("{:04}-{:02}", local.year(), local.month());
        if let Some(slot) = buckets.iter_mut().find(|b| b.label == label) {
            slot.total += 1;
            if row.correct {
                slot.correct += 1;
            }
        }
    }
    buckets
}

/// 近 `months` 个月的 `YYYY-MM` 标签（升序，最后一个是当月）
fn month_labels(today: &str, months: usize) -> Vec<String> {
    let Ok(base) = NaiveDate::parse_from_str(today, "%Y-%m-%d") else {
        return Vec::new();
    };
    let mut labels: Vec<String> = Vec::with_capacity(months);
    for back in (0..months).rev() {
        let (y, m) = shift_month(base.year(), base.month(), -(back as i32));
        labels.push(format!("{y:04}-{m:02}"));
    }
    labels
}

/// 年月加减，月溢出时进/退位（`shift_month(2026, 2, -3) == (2025, 11)`）
fn shift_month(year: i32, month: u32, delta: i32) -> (i32, u32) {
    let zero_based = year * 12 + (month as i32 - 1) + delta;
    (zero_based.div_euclid(12), (zero_based.rem_euclid(12) + 1) as u32)
}

/// 模块热力表：行是模块，列是月份，格子里是题量强度
fn write_heat(
    out: &mut impl Write,
    rows: &[(String, Vec<i64>)],
    labels: &[String],
) -> std::io::Result<()> {
    if rows.is_empty() || labels.is_empty() {
        return Ok(());
    }
    let max = rows
        .iter()
        .flat_map(|(_, counts)| counts.iter().copied())
        .max()
        .unwrap_or(0);
    let label_width = rows
        .iter()
        .map(|(m, _)| display_width(m))
        .max()
        .unwrap_or(0);
    ui::section(out, &format!("模块热力（近 {} 个月 · 每月题量）", labels.len()))?;

    // 每个格子固定 3 列（" X "），表头也按 3 列对齐；月份只显示后两位
    let mut head = String::from("  ");
    head.push_str(&" ".repeat(label_width));
    head.push(' ');
    for label in labels {
        let short: String = label.chars().skip(5).collect(); // "2026-09" → "09"
        head.push_str(&format!("{short:>2} "));
    }
    writeln!(out, "{}", ui::paint(ui::Tone::Dim, &head))?;

    for (module, counts) in rows {
        let mut line = String::from("  ");
        line.push_str(&ui::pad_display(module, label_width));
        line.push(' ');
        for count in counts {
            // 颜色只包住字符本身，两边的空格留在外面，宽度才不会算歪
            line.push(' ');
            line.push_str(&paint_cell(heat_cell(*count, max)));
            line.push(' ');
        }
        writeln!(out, "{line}")?;
    }
    writeln!(out, "  {}", ui::paint(ui::Tone::Dim, "· 无 ░ 少 ▒ 中 ▓ 多 █ 最多"))?;
    Ok(())
}

/// 给热力格子配颜色（0 暗、最热一档高亮）
fn paint_cell(cell: char) -> String {
    let s = cell.to_string();
    match cell {
        '·' => ui::paint(ui::Tone::Dim, &s),
        '█' => ui::paint(ui::Tone::Accent, &s),
        '▓' => ui::paint(ui::Tone::Ok, &s),
        _ => s,
    }
}

/// 月度趋势：每行一个月的柱条 + 题量 + 正确率
fn write_months(out: &mut impl Write, buckets: &[MonthBucket]) -> std::io::Result<()> {
    if buckets.is_empty() || buckets.iter().all(|b| b.total == 0) {
        return Ok(());
    }
    // 只画"有数据的第一月"到今天，避免前面一串空月份占版面
    let buckets = match buckets.iter().position(|b| b.total > 0) {
        Some(first) => &buckets[first..],
        None => return Ok(()),
    };
    let max = buckets.iter().map(|b| b.total).max().unwrap_or(1).max(1);
    ui::section(out, &format!("月度趋势（近 {} 个月）", buckets.len()))?;
    // 宽终端：题量条 + 正确率条并排；窄面板只留题量条，正确率降级成文字（避免折行）
    let wide = ui::terminal_width() >= 60;
    if wide {
        writeln!(
            out,
            "  {}",
            ui::paint(ui::Tone::Dim, "月份     题量           正确率")
        )?;
    }
    for b in buckets {
        let ratio = b.total as f64 / max as f64;
        let acc_ratio = if b.total > 0 {
            b.correct as f64 / b.total as f64
        } else {
            0.0
        };
        let acc = ui::pct(b.correct, b.total);
        let acc_text = ui::paint(
            if b.total == 0 {
                ui::Tone::Dim
            } else {
                ui::Tone::Accent
            },
            &format!("{acc:.1}%"),
        );
        if wide {
            writeln!(
                out,
                "  {} {} {:>4} 题  {} {}",
                ui::paint(ui::Tone::Dim, &b.label),
                ui::paint(ui::bar_tone(ratio), &ui::bar(ratio, 12)),
                b.total,
                ui::paint(
                    if b.total == 0 {
                        ui::Tone::Dim
                    } else {
                        ui::bar_tone(acc_ratio)
                    },
                    &ui::bar(acc_ratio, 12)
                ),
                acc_text
            )?;
        } else {
            writeln!(
                out,
                "  {} {} {:>4} 题 {}",
                ui::paint(ui::Tone::Dim, &b.label),
                ui::paint(ui::bar_tone(ratio), &ui::bar(ratio, 12)),
                b.total,
                acc_text
            )?;
        }
    }
    Ok(())
}

/// 火花线：按当日题量相对最大值映射到 ▁…█；全 0 返回空串（调用方跳过这一行）
fn sparkline(counts: &[i64]) -> String {
    const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let max = counts.iter().copied().max().unwrap_or(0);
    if max <= 0 {
        return String::new();
    }
    counts
        .iter()
        .map(|n| {
            let idx = if max == 1 {
                if *n > 0 { 7 } else { 0 }
            } else {
                ((*n as f64 / max as f64) * 7.0).round() as usize
            };
            BLOCKS[idx.min(7)]
        })
        .collect()
}

/// 近 7 日趋势：每天一条火花线（▁▂▃▄▅▆▇█ 按当日题量相对最大值）
fn write_trend(out: &mut impl Write, attempts: &[AttemptRow], today: &str) -> std::io::Result<()> {
    let base = match NaiveDate::parse_from_str(today, "%Y-%m-%d") {
        Ok(d) => d,
        Err(_) => return Ok(()),
    };
    let mut counts: Vec<(String, i64)> = Vec::new();
    for back in (0..TREND_DAYS).rev() {
        let day = base - Duration::days(back);
        counts.push((day.format("%Y-%m-%d").to_string(), 0));
    }
    for row in attempts {
        let at: DateTime<Utc> = row.answered_at.into();
        let day = at.with_timezone(&Local).format("%Y-%m-%d").to_string();
        if let Some(slot) = counts.iter_mut().find(|(d, _)| *d == day) {
            slot.1 += 1;
        }
    }
    let max = counts.iter().map(|(_, n)| *n).max().unwrap_or(0);
    if max == 0 {
        return Ok(());
    }
    let spark = sparkline(&counts.iter().map(|(_, n)| *n).collect::<Vec<_>>());
    let today_n = counts.last().map(|(_, n)| *n).unwrap_or(0);
    writeln!(
        out,
        "  {} 近 {} 日 {} 今日 {} 题",
        ui::paint(ui::Tone::Accent, &spark),
        TREND_DAYS,
        ui::paint(ui::Tone::Dim, &format!("最多 {max} 题/天 ·")),
        today_n
    )
}

/// 题库：总题量 + 含图/无图 + 一行一个模块（显示宽度对齐，中文模块名才不会歪）。
fn write_bank(
    out: &mut impl Write,
    bank: &[ModuleCount],
    images: ImageCounts,
) -> std::io::Result<()> {
    section(out, "题库")?;
    let total: i64 = bank.iter().map(|module| module.total).sum();
    writeln!(out, "  题量 {} · {} 模块", thousands(total), bank.len())?;
    if images.with_images > 0 || images.without_images > 0 {
        writeln!(
            out,
            "  含图 {} 题 · 无图 {} 题（随机模式默认跳过含图，-i 纳入）",
            thousands(images.with_images),
            thousands(images.without_images)
        )?;
    }
    if bank.is_empty() {
        writeln!(out, "  （题库为空：先导入题库再来统计）")?;
        return Ok(());
    }
    let name_width = bank
        .iter()
        .map(|module| display_width(&module.module))
        .max()
        .unwrap_or(0);
    let count_width = bank
        .iter()
        .map(|module| thousands(module.total).len())
        .max()
        .unwrap_or(0);
    let max_total = bank.iter().map(|m| m.total).max().unwrap_or(1).max(1);
    for module in bank {
        let ratio = module.total as f64 / max_total as f64;
        writeln!(
            out,
            "  {} {}  {}",
            ui::pad_display(&module.module, name_width),
            ui::pad_display_right(&thousands(module.total), count_width),
            ui::paint(ui::bar_tone(ratio * 0.8 + 0.2), &ui::bar(ratio, 12))
        )?;
    }
    Ok(())
}

/// 作答：两个窗口的 `题量/正确率`，近 7 日附带覆盖模块数。
fn write_attempts(
    out: &mut impl Write,
    stats: &AttemptStats,
    modules: usize,
) -> std::io::Result<()> {
    section(out, "作答")?;
    let labels = ["近 24 小时", "近 7 日"];
    let width = labels
        .iter()
        .map(|label| display_width(label))
        .max()
        .unwrap_or(0)
        + 1;
    writeln!(
        out,
        "  {}{}",
        pad_display(labels[0], width),
        fmt_ratio(stats.day_right, stats.day_total)
    )?;
    let mut week = fmt_ratio(stats.week_right, stats.week_total);
    if stats.week_total > 0 && modules > 0 {
        week.push_str(&format!(" · 覆盖 {modules} 个模块"));
    }
    writeln!(out, "  {}{week}", pad_display(labels[1], width))
}

/// 复习面板：到期数 + 四档条数 + 平均 ease + 累计答错。
fn write_review(out: &mut impl Write, panel: &ReviewPanel) -> std::io::Result<()> {
    section(out, "复习面板")?;
    writeln!(
        out,
        "  到期 {} 题 · learning {} · review {} · graduated {} · suspended {}",
        panel.due, panel.learning, panel.review, panel.graduated, panel.suspended
    )?;
    writeln!(
        out,
        "  平均 ease {} · 累计答错 {} 次",
        fmt_ease(panel.avg_ease()),
        panel.wrong_sum
    )?;
    if panel.total == 0 {
        writeln!(out, "  （暂无复习条目：练习或套卷答错一题就会自动入队）")?;
    }
    Ok(())
}

/// 错题本：错过的题数 + 最集中的模块。
fn write_wrongbook(
    out: &mut impl Write,
    panel: &ReviewPanel,
    top: Option<&(String, i64)>,
    by_module: &[(String, i64)],
) -> std::io::Result<()> {
    section(out, "错题本")?;
    if panel.wrong_questions.is_empty() {
        return writeln!(out, "  暂无错题");
    }
    let wrong = panel.wrong_questions.len();
    match top {
        Some((module, count)) => {
            writeln!(out, "  {wrong} 题 · 最集中在 {module}（{count} 题）")?
        }
        None => writeln!(out, "  {wrong} 题")?,
    }
    if by_module.len() > 1 {
        let label_width = by_module
            .iter()
            .map(|(m, _)| display_width(m))
            .max()
            .unwrap_or(0);
        writeln!(
            out,
            "  {}",
            ui::paint(ui::Tone::Dim, "按模块：")
        )?;
        ui::bar_list(out, by_module, label_width, 12)?;
    }
    Ok(())
}

/// 套卷：已交卷份数 + 这些卷的累计作答与正确率。
fn write_papers(out: &mut impl Write, totals: &PaperTotals) -> std::io::Result<()> {
    section(out, "套卷")?;
    writeln!(
        out,
        "  已交卷 {} 份 · 累计作答 {}",
        totals.count,
        fmt_ratio(totals.correct, totals.answered)
    )
}

/// 连续刷题天数。
fn write_streak(out: &mut impl Write, streak: i64) -> std::io::Result<()> {
    section(out, "连续刷题")?;
    if streak > 0 {
        writeln!(out, "  连续 {streak} 天")
    } else {
        writeln!(out, "  连续 0 天（今天和昨天都没有作答）")
    }
}

/// 收尾提示：有到期复习就引导去复习，否则引导去练习。
fn write_hint(out: &mut impl Write, due: i64) -> std::io::Result<()> {
    writeln!(out)?;
    if due > 0 {
        writeln!(out, "提示：输入 review 开始复习")
    } else {
        writeln!(out, "提示：输入 practice <模块> 开始练习")
    }
}

// ============================================================
// 单测
// ============================================================

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    /// 线上 v2 schema 原文；内存库里跑一遍，保证本模块的 SurrealQL 与 SCHEMAFULL 约束一致。
    const MIGRATION_V2: &str = include_str!("../../../migrations/shuati/0002_m2_m3_m4.surql");
    /// 多用户：review_item / attempt 的 owner 字段（replay 写入要对齐）
    const MIGRATION_V4: &str = include_str!("../../../migrations/shuati/0004_auth.surql");

    fn utc(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("测试时间戳合法")
            .with_timezone(&Utc)
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    fn attempt_row(question: &RecordId, correct: bool, at: DateTime<Utc>) -> AttemptRow {
        AttemptRow {
            question: question.clone(),
            correct,
            answered_at: Datetime::from(at),
        }
    }

    fn review_row(key: &str, state: &str, ease: f64, wrong: i64, due: DateTime<Utc>) -> ReviewRow {
        ReviewRow {
            question: RecordId::new("question", key),
            state: state.to_string(),
            ease,
            wrong_count: wrong,
            due_at: Datetime::from(due),
        }
    }

    // ---------------- 纯逻辑 ----------------

    /// 构造一条作答（纯内存，只给窗口/月度聚合用；不连库）
    fn attempt_at(ts: &str, correct: bool) -> AttemptRow {
        let at: DateTime<Utc> = DateTime::parse_from_rfc3339(ts)
            .expect("测试时间戳合法")
            .with_timezone(&Utc);
        AttemptRow {
            question: RecordId::new("question", "q"),
            correct,
            answered_at: Datetime::from(at),
        }
    }

    #[test]
    fn shift_month_handles_year_boundaries() {
        assert_eq!(shift_month(2026, 2, -3), (2025, 11));
        assert_eq!(shift_month(2026, 1, -1), (2025, 12));
        assert_eq!(shift_month(2026, 12, 1), (2027, 1));
        assert_eq!(shift_month(2026, 6, 0), (2026, 6));
    }

    #[test]
    fn monthly_buckets_group_by_local_month() {
        let attempts = vec![
            attempt_at("2026-06-01T10:00:00Z", true),
            attempt_at("2026-06-02T10:00:00Z", false),
            attempt_at("2026-05-20T10:00:00Z", true),
            attempt_at("2025-11-01T10:00:00Z", true), // 超出 6 个月窗口
        ];
        let buckets = monthly_buckets(&attempts, "2026-06-15", 6);
        assert_eq!(buckets.len(), 6);
        assert_eq!(buckets[0].label, "2026-01");
        assert_eq!(buckets[5].label, "2026-06");
        assert_eq!(buckets[5].total, 2, "当月两题");
        assert_eq!(buckets[5].correct, 1);
        assert_eq!(buckets[4].total, 1, "上月一题");
        assert!(buckets.iter().all(|b| b.label != "2025-11"));
    }

    #[test]
    fn heat_cell_has_four_levels_and_zero() {
        assert_eq!(heat_cell(0, 10), '·');
        assert_eq!(heat_cell(1, 10), '░');
        assert_eq!(heat_cell(3, 10), '▒');
        assert_eq!(heat_cell(6, 10), '▓');
        assert_eq!(heat_cell(9, 10), '█');
        assert_eq!(heat_cell(5, 0), '·', "max 为 0 不能除零");
    }

    #[test]
    fn heat_rows_group_by_module_and_month() {
        let modules: BTreeMap<String, String> = [
            (rid_key(&RecordId::new("question", "h1")), "数量关系".to_string()),
            (rid_key(&RecordId::new("question", "h2")), "数量关系".to_string()),
            (rid_key(&RecordId::new("question", "h3")), "常识判断".to_string()),
        ]
        .into_iter()
        .collect();
        let attempts = vec![
            attempt_at("2026-06-01T10:00:00Z", true),
            attempt_at("2026-06-02T10:00:00Z", false),
            attempt_at("2026-05-20T10:00:00Z", true),
        ];
        // h1/h2 都映射到"数量关系"，h3 是"常识判断"？构造时用 rid 对齐：
        let mut attempts = attempts;
        attempts[0].question = RecordId::new("question", "h1");
        attempts[1].question = RecordId::new("question", "h2");
        attempts[2].question = RecordId::new("question", "h3");

        let rows = heat_rows(&attempts, &modules, "2026-06-15", 3);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "数量关系", "题量多的模块排前面");
        assert_eq!(rows[0].1, vec![0, 0, 2], "4/5/6 月：只有 6 月两题");
        assert_eq!(rows[1].0, "常识判断");
        assert_eq!(rows[1].1, vec![0, 1, 0], "5 月一题");
    }

    #[test]
    fn month_labels_are_ascending_and_end_with_current() {
        let labels = month_labels("2026-02-10", 3);
        assert_eq!(labels, vec!["2025-12", "2026-01", "2026-02"]);
        assert!(month_labels("not-a-date", 3).is_empty());
    }

    #[test]
    fn write_months_renders_volume_and_accuracy_bars() {
        let buckets = vec![
            MonthBucket { label: "2026-05".into(), total: 10, correct: 7 },
            MonthBucket { label: "2026-06".into(), total: 0, correct: 0 },
        ];
        std::env::set_var("SHUATI_WIDTH", "96");
        let mut out = Vec::new();
        write_months(&mut out, &buckets).expect("渲染");
        let text = String::from_utf8(out).expect("utf8");
        std::env::remove_var("SHUATI_WIDTH");
        assert!(text.contains("月份"), "宽版应有表头：{text}");
        assert!(text.contains("2026-05"), "{text}");
        assert!(text.contains("70.0%"), "{text}");
        // 每行两条条：题量满格 + 正确率 70%
        assert!(text.matches('█').count() >= 8, "{text}");
    }

    #[test]
    fn monthly_buckets_empty_and_bad_today() {
        assert!(monthly_buckets(&[], "2026-06-15", 6).iter().all(|b| b.total == 0));
        assert!(monthly_buckets(&[], "不是日期", 6).is_empty());
    }

    #[test]
    fn sparkline_maps_counts_to_blocks() {
        assert_eq!(sparkline(&[0, 0, 0]), "", "全 0 不画");
        assert_eq!(sparkline(&[1, 0, 1]), "█▁█", "最大值只有 1 时，有量即满格");
        let line = sparkline(&[0, 1, 2, 4]);
        let chars: Vec<char> = line.chars().collect();
        assert_eq!(chars.len(), 4);
        assert_eq!(chars[0], '▁');
        assert_eq!(chars[3], '█', "最大值应为满格");
        assert!(chars[1] < chars[2] && chars[2] < chars[3], "{line}");
    }

    #[test]
    fn streak_days_handles_empty_and_invalid_input() {
        assert_eq!(streak_days(&[], "2026-11-30"), 0);
        assert_eq!(streak_days(&strings(&["不是日期"]), "2026-11-30"), 0);
        assert_eq!(streak_days(&strings(&["2026-11-30"]), "坏 today"), 0);
    }

    #[test]
    fn streak_days_counts_today_then_backwards() {
        assert_eq!(
            streak_days(&strings(&["2026-11-30"]), "2026-11-30"),
            1,
            "只有今天"
        );
        assert_eq!(
            streak_days(&strings(&["2026-11-30", "2026-11-29"]), "2026-11-30"),
            2,
            "今天 + 昨天"
        );
        assert_eq!(
            streak_days(
                &strings(&["2026-11-30", "2026-11-29", "2026-11-28"]),
                "2026-11-30"
            ),
            3
        );
        // 同一天多条记录不重复计数
        assert_eq!(
            streak_days(&strings(&["2026-11-30", "2026-11-30"]), "2026-11-30"),
            1
        );
    }

    #[test]
    fn streak_days_keeps_yesterday_when_today_is_missing() {
        // 今天还没刷：从昨天起算，仍算连续
        assert_eq!(
            streak_days(&strings(&["2026-11-29", "2026-11-28"]), "2026-11-30"),
            2
        );
        // 今天、昨天都没刷：断，清零
        assert_eq!(streak_days(&strings(&["2026-11-28"]), "2026-11-30"), 0);
    }

    #[test]
    fn streak_days_resets_on_gap_and_ignores_future() {
        // 11-27 缺一天：连续段只到 11-29，共 2 天
        assert_eq!(
            streak_days(
                &strings(&["2026-11-30", "2026-11-29", "2026-11-26"]),
                "2026-11-30"
            ),
            2
        );
        // 全是未来日期：既不是今天也不是昨天，连续 0
        assert_eq!(
            streak_days(&strings(&["2026-12-05", "2026-12-06"]), "2026-11-30"),
            0
        );
        // 未来日期混进来不拉长当前连续段
        assert_eq!(
            streak_days(
                &strings(&["2026-11-30", "2026-11-29", "2026-12-01", "2026-12-02"]),
                "2026-11-30"
            ),
            2
        );
    }

    #[test]
    fn fmt_ratio_renders_percent_and_zero_denominator() {
        assert_eq!(fmt_ratio(42, 50), "42/50（84.0%）");
        assert_eq!(fmt_ratio(50, 50), "50/50（100.0%）");
        assert_eq!(fmt_ratio(0, 4), "0/4（0.0%）");
        assert_eq!(fmt_ratio(0, 0), "0/0（—）");
        assert_eq!(fmt_ratio(5, 0), "0/0（—）", "没有分母时不能假装有数据");
        assert_eq!(fmt_ratio(0, -3), "0/0（—）");
    }

    #[test]
    fn fold_local_dates_uses_given_timezone() {
        // 2026-11-30T16:30Z：东八区已跨到 12-01，西五区还是 11-30
        let stamps = vec![utc("2026-11-30T16:30:00Z"), utc("2026-11-30T01:00:00Z")];
        let east8 = FixedOffset::east_opt(8 * 3600).expect("合法时区");
        let west5 = FixedOffset::west_opt(5 * 3600).expect("合法时区");

        assert_eq!(
            fold_local_dates(&stamps, &east8),
            strings(&["2026-11-30", "2026-12-01"])
        );
        assert_eq!(
            fold_local_dates(&stamps, &west5),
            strings(&["2026-11-29", "2026-11-30"])
        );

        // 同一个时间戳：东八区落在次日、西五区还在当天，连续天数的结论必须跟着时区走
        let east_days = fold_local_dates(&stamps[..1], &east8);
        let west_days = fold_local_dates(&stamps[..1], &west5);
        assert_eq!(east_days, strings(&["2026-12-01"]));
        assert_eq!(west_days, strings(&["2026-11-30"]));
        assert_eq!(streak_days(&east_days, "2026-12-01"), 1);
        assert_eq!(
            streak_days(&east_days, "2026-11-30"),
            0,
            "东八区里 16:30Z 已是 12-01，对 11-30 而言是未来"
        );

        assert!(fold_local_dates(&[], &east8).is_empty());
    }

    #[test]
    fn window_stats_splits_24h_and_7d() {
        let now = utc("2026-11-30T12:00:00Z");
        let q1 = RecordId::new("question", "w1");
        let q2 = RecordId::new("question", "w2");
        let rows = vec![
            attempt_row(&q1, true, now - Duration::hours(1)),
            attempt_row(&q1, false, now - Duration::hours(2)),
            attempt_row(&q2, true, now - Duration::days(3)),
            attempt_row(&q2, true, now - Duration::days(8)), // 超出 7 日窗口
        ];
        let stats = window_stats(&rows, now);
        assert_eq!((stats.day_total, stats.day_right), (2, 1));
        assert_eq!((stats.week_total, stats.week_right), (3, 2));
        assert_eq!(stats.week_questions.len(), 2, "近 7 日的题按 id 去重");
        assert_eq!(stats.week_questions[0], q1, "按首次出现顺序留 id");

        let empty = window_stats(&[], now);
        assert_eq!(
            empty,
            AttemptStats::default(),
            "空输入一律 0（没有 GROUP ALL 的空数组坑）"
        );
    }

    #[test]
    fn review_panel_aggregates_states_due_and_ease() {
        let now = utc("2026-11-30T12:00:00Z");
        let rows = vec![
            review_row("r1", "learning", 2.5, 3, now - Duration::hours(1)), // 到期
            review_row("r2", "review", 2.0, 0, now + Duration::days(1)),    // 未到期
            review_row("r3", "graduated", 2.0, 0, now - Duration::days(1)), // 毕业不算到期
            review_row("r4", "suspended", 1.5, 0, now - Duration::days(1)), // 挂起不算到期
        ];
        let panel = ReviewPanel::from_rows(&rows, now);
        assert_eq!(panel.total, 4);
        assert_eq!(panel.due, 1, "只有 learning 且 due_at <= now 的算到期");
        assert_eq!(
            (
                panel.learning,
                panel.review,
                panel.graduated,
                panel.suspended
            ),
            (1, 1, 1, 1)
        );
        assert_eq!(panel.wrong_sum, 3);
        assert_eq!(panel.wrong_questions, vec![RecordId::new("question", "r1")]);
        assert_eq!(panel.avg_ease(), Some(2.0), "(2.5+2.0+2.0+1.5)/4");
        assert_eq!(fmt_ease(panel.avg_ease()), "2.00", "固定两位小数");

        let empty = ReviewPanel::from_rows(&[], now);
        assert_eq!(empty.due, 0);
        assert_eq!(empty.total, 0);
        assert_eq!(empty.avg_ease(), None);
        assert_eq!(fmt_ease(empty.avg_ease()), "—");
    }

    #[test]
    fn wrong_by_module_sorts_by_count_then_name() {
        let modules: BTreeMap<String, String> = [
            (rid_key(&RecordId::new("question", "q1")), "数量关系".to_string()),
            (rid_key(&RecordId::new("question", "q2")), "常识判断".to_string()),
            (rid_key(&RecordId::new("question", "q3")), "常识判断".to_string()),
            (rid_key(&RecordId::new("question", "q4")), "言语理解与表达".to_string()),
        ]
        .into_iter()
        .collect();
        let wrong = vec![
            RecordId::new("question", "q1"),
            RecordId::new("question", "q2"),
            RecordId::new("question", "q3"),
            RecordId::new("question", "q4"),
            RecordId::new("question", "missing"), // 查不到模块的忽略
        ];
        let rows = wrong_by_module(&wrong, &modules);
        assert_eq!(rows[0], ("常识判断".to_string(), 2));
        // 同为 1 题：按模块名的码位升序（不是拼音序，避免依赖 locale）
        assert_eq!(rows[1].0, "数量关系");
        assert_eq!(rows[2].0, "言语理解与表达");
        assert!(rows.iter().all(|(_, n)| *n > 0));
    }

    #[test]
    fn top_module_picks_most_frequent_and_breaks_ties() {
        let modules: BTreeMap<String, String> = [
            ("question:a".to_string(), "数量关系".to_string()),
            ("question:b".to_string(), "数量关系".to_string()),
            ("question:c".to_string(), "常识判断".to_string()),
        ]
        .into_iter()
        .collect();
        let a = RecordId::new("question", "a");
        let b = RecordId::new("question", "b");
        let c = RecordId::new("question", "c");

        assert_eq!(
            top_module(&[a.clone(), b.clone(), c.clone()], &modules),
            Some(("数量关系".to_string(), 2))
        );
        // 题数并列时取模块名字典序最小的（常 < 数），保证输出稳定
        assert_eq!(
            top_module(&[a, c], &modules),
            Some(("常识判断".to_string(), 1))
        );
        // 查不到模块的题直接略过；全查不到就不硬编 top1
        assert_eq!(
            top_module(&[RecordId::new("question", "missing")], &modules),
            None
        );
        assert_eq!(top_module(&[], &modules), None);
    }

    #[test]
    fn paper_totals_sums_finished_sessions() {
        let rows = vec![
            PaperRow {
                answered_count: 10,
                correct_count: 7,
            },
            PaperRow {
                answered_count: 5,
                correct_count: 5,
            },
        ];
        assert_eq!(
            paper_totals(&rows),
            PaperTotals {
                count: 2,
                answered: 15,
                correct: 12
            }
        );
        assert_eq!(fmt_ratio(12, 15), "12/15（80.0%）");

        // 计数异常（负数）按 0 计，不产出负正确率
        let dirty = vec![PaperRow {
            answered_count: -3,
            correct_count: -1,
        }];
        assert_eq!(paper_totals(&dirty).answered, 0);
        assert_eq!(paper_totals(&[]), PaperTotals::default());
    }

    #[test]
    fn thousands_groups_digits() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(515), "515");
        assert_eq!(thousands(28665), "28,665");
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(thousands(-8477), "-8,477");
    }

    // ---------------- 数据库薄层：mem:// + 真实 v2 schema ----------------

    /// 内存库：M1（question / meta）+ v2 schema（attempt / review_item / practice_session …）。
    async fn test_client(db_name: &str) -> Surreal<Any> {
        let client = surrealdb::engine::any::connect("mem://")
            .await
            .expect("内存引擎可用");
        client
            .use_ns("shuati")
            .use_db(db_name)
            .await
            .expect("命名空间可用");
        shuati_core::db::migrate(&client)
            .await
            .expect("M1 schema 应用失败");
        client
            .query(MIGRATION_V2)
            .await
            .expect("v2 schema 应用失败")
            .check()
            .expect("v2 schema 无错误");
        client
            .query(MIGRATION_V4)
            .await
            .expect("v4 schema 应用失败")
            .check()
            .expect("v4 schema 无错误");
        client
    }

    /// 与 `Db::module_counts()` 同一条查询（测试里没有 `Db` 句柄，只能照抄一份）。
    async fn bank_of(client: &Surreal<Any>) -> Vec<ModuleCount> {
        client
            .query("SELECT module, count() AS total FROM question GROUP BY module ORDER BY module")
            .await
            .expect("查模块题量失败")
            .take(0)
            .expect("解析模块题量失败")
    }

    async fn seed_question(client: &Surreal<Any>, key: &str, module: &str) -> RecordId {
        client
            .query(
                "CREATE type::record('question', $key) CONTENT { \
                    module: $module, qtype: 'single', stem: '<p>1 + 1 = ?</p>', \
                    options: [{ key: 'A', text: '2' }, { key: 'B', text: '3' }], \
                    answer: ['A'], explanation: NONE, sources: [], weight: 1, \
                    tags: [], images: [], hash: $key, dup_candidates: [], \
                    qid: NONE, material_id: NONE }",
            )
            .bind(("key", key.to_string()))
            .bind(("module", module.to_string()))
            .await
            .expect("建题失败")
            .check()
            .expect("建题语句无错误");
        RecordId::new("question", key)
    }

    async fn seed_attempt(
        client: &Surreal<Any>,
        question: &RecordId,
        correct: bool,
        at: DateTime<Utc>,
    ) {
        client
            .query(
                "CREATE attempt CONTENT { question: $q, session: NONE, paper: NONE, \
                 mode: 'practice', seq: 1, chosen: ['A'], correct: $ok, elapsed_ms: 900, \
                 review_grade: NONE, answered_at: $at, device_id: 'test-device', \
                 created_at: time::now(), updated_at: time::now() }",
            )
            .bind(("q", question.clone()))
            .bind(("ok", correct))
            .bind(("at", Datetime::from(at)))
            .await
            .expect("写作答失败")
            .check()
            .expect("写作答语句无错误");
    }

    /// 含图题（image 字段非空）：用来验证 stats 的「含图/无图」那一行
    async fn seed_image_question(client: &Surreal<Any>, key: &str, module: &str) -> RecordId {
        client
            .query(
                "CREATE type::record('question', $key) CONTENT { \
                    module: $m, qtype: 'single', stem: '<p>题干</p>', \
                    options: [{ key: 'A', text: '甲' }], answer: ['A'], sources: [], weight: 1, \
                    tags: ['含图'], images: ['images/x.png'], hash: $key, dup_candidates: [] }",
            )
            .bind(("key", key.to_string()))
            .bind(("m", module.to_string()))
            .await
            .expect("建含图题失败")
            .check()
            .expect("建含图题无错误");
        RecordId::new("question", key.to_string())
    }

    async fn seed_review(
        client: &Surreal<Any>,
        question: &RecordId,
        state: &str,
        ease: f64,
        wrong: i64,
        due: DateTime<Utc>,
    ) {
        client
            .query(
                "CREATE review_item CONTENT { question: $q, state: $state, ease: $ease, \
                 interval_days: 1.0, repetitions: 1, lapses: 0, due_at: $due, \
                 last_reviewed_at: NONE, last_result: NONE, wrong_count: $wrong, \
                 device_id: 'test-device', created_at: time::now(), updated_at: time::now() }",
            )
            .bind(("q", question.clone()))
            .bind(("state", state.to_string()))
            .bind(("ease", ease))
            .bind(("wrong", wrong))
            .bind(("due", Datetime::from(due)))
            .await
            .expect("写复习条目失败")
            .check()
            .expect("写复习条目语句无错误");
    }

    async fn seed_session(
        client: &Surreal<Any>,
        mode: &str,
        status: &str,
        answered: i64,
        correct: i64,
    ) {
        client
            .query(
                "CREATE practice_session CONTENT { mode: $mode, status: $status, \
                 title: '测试卷', module: NONE, paper: NONE, order_mode: 'sequential', \
                 weighted: false, question_count: $n, questions: [], cursor: $n, \
                 answered_count: $answered, correct_count: $correct, \
                 started_at: time::now(), finished_at: time::now(), elapsed_ms: 1000, \
                 device_id: 'test-device', created_at: time::now(), updated_at: time::now() }",
            )
            .bind(("mode", mode.to_string()))
            .bind(("status", status.to_string()))
            .bind(("n", answered))
            .bind(("answered", answered))
            .bind(("correct", correct))
            .await
            .expect("写会话失败")
            .check()
            .expect("写会话语句无错误");
    }

    #[tokio::test]
    async fn empty_db_panel_still_prints_every_section() {
        let client = test_client("stats_empty").await;
        let mut out = Vec::new();
        flow_on(&client, &[], &mut out)
            .await
            .expect("空库 stats 不应失败");
        let text = String::from_utf8(out).expect("输出为 UTF-8");

        assert!(text.contains("题库"), "{text}");
        assert!(text.contains("题量 0 · 0 模块"), "{text}");
        assert!(text.contains("（题库为空：先导入题库再来统计）"), "{text}");
        assert!(text.contains("近 24 小时 0/0（—）"), "{text}");
        assert!(text.contains("近 7 日    0/0（—）"), "{text}");
        assert!(
            text.contains("到期 0 题 · learning 0 · review 0 · graduated 0 · suspended 0"),
            "{text}"
        );
        assert!(text.contains("平均 ease — · 累计答错 0 次"), "{text}");
        assert!(text.contains("（暂无复习条目"), "{text}");
        assert!(text.contains("暂无错题"), "{text}");
        assert!(text.contains("已交卷 0 份 · 累计作答 0/0（—）"), "{text}");
        assert!(text.contains("连续 0 天（今天和昨天都没有作答）"), "{text}");
        assert!(text.contains("输入 practice <模块> 开始练习"), "{text}");
        assert_eq!(
            text.matches("0/0（—）").count(),
            3,
            "24 小时 / 7 日 / 套卷三处零分母都要给出说明"
        );
    }

    #[tokio::test]
    async fn seeded_panel_reports_windows_review_wrongbook_and_papers() {
        let client = test_client("stats_seeded").await;
        let now = Utc::now();

        // 含图/无图分布：s1 改成含图题，其余无图
        let q1 = seed_image_question(&client, "s1", "数量关系").await;
        let q2 = seed_question(&client, "s2", "常识判断").await;
        let q3 = seed_question(&client, "s3", "数量关系").await;
        let q4 = seed_question(&client, "s4", "数量关系").await;

        // 近 24 小时 2 题（1 对）、近 7 日再补 1 对；另有一条 8 天前的落在窗口外
        seed_attempt(&client, &q1, true, now - Duration::hours(1)).await;
        seed_attempt(&client, &q1, false, now - Duration::hours(2)).await;
        seed_attempt(&client, &q2, true, now - Duration::days(3)).await;
        seed_attempt(&client, &q2, true, now - Duration::days(8)).await;

        seed_review(&client, &q1, "learning", 2.5, 3, now - Duration::hours(1)).await;
        seed_review(&client, &q2, "review", 2.0, 0, now + Duration::days(1)).await;
        seed_review(&client, &q3, "graduated", 2.0, 0, now - Duration::days(2)).await;
        seed_review(&client, &q4, "suspended", 1.5, 0, now - Duration::days(2)).await;

        // 只有「已交卷的套卷」计入：active 的会话不算
        seed_session(&client, "paper", "finished", 10, 7).await;
        seed_session(&client, "paper", "active", 5, 5).await;

        let bank = bank_of(&client).await;
        let mut out = Vec::new();
        flow_on(&client, &bank, &mut out)
            .await
            .expect("有数据的 stats 不应失败");
        let text = String::from_utf8(out).expect("输出为 UTF-8");

        assert!(text.contains("题量 4 · 2 模块"), "{text}");
        assert!(
            text.contains("含图 1 题 · 无图 3 题"),
            "含图分布应进面板：{text}"
        );
        assert!(text.contains("常识判断 1"), "{text}");
        assert!(text.contains("数量关系 3"), "{text}");

        assert!(text.contains("近 24 小时 1/2（50.0%）"), "{text}");
        assert!(
            text.contains("2/3（66.7%） · 覆盖 2 个模块"),
            "近 7 日 3 题 / 2 对，覆盖 q1、q2 两个模块；{text}"
        );

        assert!(
            text.contains("到期 1 题 · learning 1 · review 1 · graduated 1 · suspended 1"),
            "{text}"
        );
        assert!(text.contains("平均 ease 2.00 · 累计答错 3 次"), "{text}");

        assert!(text.contains("1 题 · 最集中在 数量关系（1 题）"), "{text}");
        assert!(
            text.contains("已交卷 1 份 · 累计作答 7/10（70.0%）"),
            "{text}"
        );
        assert!(text.contains("连续 1 天"), "{text}");
        assert!(text.contains("输入 review 开始复习"), "{text}");
    }

    // ---------------- 端到端：临时嵌入库（surrealkv 文件），不碰线上 ----------------

    /// 建一个临时嵌入库：先用未认证连接写 root 用户，再按线上同款凭据用 `Db::connect`
    /// 重连并建 schema。全程不碰线上库。
    async fn test_db(tag: &str) -> (Db, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("shuati-stats-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let url = format!("surrealkv://{}", dir.display());
        {
            let boot = surrealdb::engine::any::connect(&url)
                .await
                .expect("打开临时嵌入库失败");
            boot.use_ns("shuati")
                .use_db("main")
                .await
                .expect("选库失败");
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
        shuati_core::db::migrate(db.client())
            .await
            .expect("M1 schema 应用失败");
        db.client()
            .query(MIGRATION_V2)
            .await
            .expect("v2 schema 应用失败")
            .check()
            .expect("v2 schema 无错误");
        (db, dir)
    }

    #[tokio::test]
    async fn flow_matches_review_due_count_on_embedded_db() {
        let (db, dir) = test_db("flow").await;

        // 空库：`flow` 的完整签名跑通，不 panic
        let mut out = Vec::new();
        flow(&db, &[], &mut out).await.expect("空库 stats 不应失败");
        let text = String::from_utf8(out).expect("输出为 UTF-8");
        assert!(text.contains("题量 0 · 0 模块"), "{text}");
        assert!(text.contains("到期 0 题"), "{text}");
        assert!(text.contains("输入 practice <模块> 开始练习"), "{text}");

        // 有数据：到期数必须与 review 模块的计数完全一致（同一口径）
        let q1 = seed_question(db.client(), "f1", "数量关系").await;
        let q2 = seed_question(db.client(), "f2", "常识判断").await;
        let now = Utc::now();
        seed_review(
            db.client(),
            &q1,
            "learning",
            2.5,
            4,
            now - Duration::hours(1),
        )
        .await;
        seed_review(db.client(), &q2, "review", 2.0, 0, now + Duration::days(2)).await;
        seed_attempt(db.client(), &q1, false, now - Duration::hours(3)).await;

        let mut out = Vec::new();
        flow(&db, &[], &mut out).await.expect("stats 失败");
        let text = String::from_utf8(out).expect("输出为 UTF-8");

        let due = crate::review::due_count(&db).await.expect("到期计数失败");
        assert_eq!(due, 1);
        assert!(
            text.contains("到期 1 题 · learning 1 · review 1 · graduated 0 · suspended 0"),
            "{text}"
        );
        assert!(text.contains("题量 2 · 2 模块"), "{text}");
        assert!(text.contains("近 24 小时 0/1（0.0%）"), "{text}");
        assert!(text.contains("1 题 · 最集中在 数量关系（1 题）"), "{text}");
        assert!(text.contains("输入 review 开始复习"), "{text}");

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- 首页（HomeData）的纯逻辑 ----

    fn attempt_of(qid: &str, ts: &str, correct: bool) -> AttemptRow {
        let at: DateTime<Utc> = DateTime::parse_from_rfc3339(ts)
            .expect("测试时间戳合法")
            .with_timezone(&Utc);
        AttemptRow {
            question: RecordId::new("question", qid),
            correct,
            answered_at: Datetime::from(at),
        }
    }

    fn now_at(ts: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(ts)
            .expect("测试时间戳合法")
            .with_timezone(&Utc)
    }

    #[test]
    fn last_days_returns_seven_buckets_oldest_first() {
        let now = now_at("2026-12-02T09:00:00+08:00");
        let rows = vec![
            attempt_of("a", "2026-12-02T08:00:00+08:00", true), // 今天
            attempt_of("b", "2026-12-02T07:00:00+08:00", false), // 今天
            attempt_of("c", "2026-11-30T20:00:00+08:00", true), // 两天前
            attempt_of("d", "2026-11-20T20:00:00+08:00", true), // 窗口外
        ];
        let days = last_days(&rows, now, 7);
        assert_eq!(days.len(), 7);
        assert_eq!(days[0].label, "周四", "{}", days[0].label); // 12-26
        assert_eq!(days[6].label, "周三", "{}", days[6].label); // 12-02 今天
        assert_eq!(days[6].count, 2, "今天两题：{days:?}");
        assert_eq!(days[4].count, 1, "11-30 一题：{days:?}");
        assert_eq!(days.iter().map(|d| d.count).sum::<i64>(), 3, "窗口外不计");
    }

    #[test]
    fn module_stats_only_counts_recent_attempts() {
        let now = now_at("2026-12-02T09:00:00+08:00");
        let bank = vec![
            ModuleCount { module: "常识判断".into(), total: 10 },
            ModuleCount { module: "数量关系".into(), total: 5 },
            ModuleCount { module: "政治理论".into(), total: 3 },
        ];
        let modules: BTreeMap<String, String> = [
            ("question:a".to_string(), "常识判断".to_string()),
            ("question:b".to_string(), "常识判断".to_string()),
            ("question:c".to_string(), "数量关系".to_string()),
        ]
        .into_iter()
        .collect();
        let rows = vec![
            attempt_of("a", "2026-12-01T10:00:00+08:00", true),
            attempt_of("b", "2026-11-01T10:00:00+08:00", false), // 30 天外
            attempt_of("c", "2026-11-20T10:00:00+08:00", true),
        ];
        let stats = module_stats(&bank, &rows, &modules, now);
        assert_eq!(stats.len(), 3);
        assert_eq!(stats[0].module, "常识判断");
        assert_eq!((stats[0].answered, stats[0].correct), (1, 1));
        assert_eq!((stats[1].answered, stats[1].correct), (1, 1));
        // 没有任何作答的模块保留题库题量，计数为 0
        assert_eq!((stats[2].answered, stats[2].correct), (0, 0));
        assert_eq!(stats[2].total, 3);
    }

    #[test]
    fn local_day_start_is_at_or_before_now() {
        let now = now_at("2026-12-02T09:00:00+08:00");
        let cutoff = local_day_start_utc(now);
        assert!(cutoff <= now, "{cutoff} 应不晚于 {now}");
        assert!(now - cutoff < Duration::days(2), "零点折算不该差出一天以上");
    }

}
