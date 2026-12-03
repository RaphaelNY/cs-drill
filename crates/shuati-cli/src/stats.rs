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
//! - [`fetch`]：库行结构与 `*_on(client: &Surreal<Any>)` 查询薄层，只把行取回来；
//! - [`aggregate`]：纯聚合（[`streak_days`] / [`fmt_ratio`] / 日期折算 / 各区块计数），不碰数据库；
//! - [`render`]：`write_*` 打印，只读聚合结果、只写字节；
//! - [`home`]：[`HomeData`] 与 [`home_data`]，全屏首页那一屏的并发取数。
//!
//! [`flow`] 只负责把这三段串起来：取数 → 聚合 → 打印。

pub mod aggregate;
pub mod fetch;
pub mod home;
pub mod render;

pub use self::aggregate::{fmt_ratio, streak_days};
pub use self::home::{home_data, DayCount, HomeData, ModuleStat, ResumeInfo};

use self::aggregate::{
    distinct_module_count, heat_rows, local_today, month_labels, monthly_buckets, paper_totals,
    streak_of, top_module, window_stats, wrong_by_module, ReviewPanel,
};
use self::fetch::{
    fetch_attempts_on, fetch_finished_papers_on, fetch_image_counts_on, fetch_modules_on,
    fetch_review_rows_on,
};
use self::render::{
    write_attempts, write_bank, write_heat, write_hint, write_months, write_papers, write_review,
    write_streak, write_trend, write_wrongbook,
};

use crate::db::{Db, ModuleCount};
use anyhow::{Context, Result};
use chrono::{Duration, Utc};
use std::io::Write;
use surrealdb::engine::any::Any;
use surrealdb::types::{Datetime, RecordId};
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

/// 模块正确率的统计窗口（天）。
const MODULE_WINDOW_DAYS: i64 = 30;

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

#[cfg(test)]
mod tests {
    use super::aggregate::*;
    use super::fetch::*;
    use super::render::*;
    use super::*;
    use crate::db::rid_key;
    use chrono::{DateTime, FixedOffset};
    use std::collections::BTreeMap;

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
