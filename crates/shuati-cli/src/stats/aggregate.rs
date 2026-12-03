//! `stats` 的纯聚合层：不碰数据库、不写字节，全部可穷举单测。
//!
//! 取数见 [`super::fetch`]，渲染见 [`super::render`]。

use super::fetch::{AttemptRow, PaperRow, ReviewRow};
use super::home::{DayCount, ModuleStat};
use super::{DATE_FMT, DAY_HOURS, MODULE_WINDOW_DAYS, WEEK_DAYS};

use crate::db::{rid_key, ModuleCount};
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone, Utc, Weekday};
use std::collections::{BTreeMap, BTreeSet};
use surrealdb::types::RecordId;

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
pub(super) fn fold_local_dates<Tz>(stamps: &[DateTime<Utc>], tz: &Tz) -> Vec<String>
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
pub(super) fn local_today() -> String {
    Local::now().format(DATE_FMT).to_string()
}

/// 近 [`super::FETCH_DAYS`] 天作答的连续天数。
pub(super) fn streak_of(attempts: &[AttemptRow], today: &str) -> i64 {
    let stamps: Vec<DateTime<Utc>> = attempts.iter().map(|row| row.answered_at.into()).collect();
    streak_days(&fold_local_dates(&stamps, &Local), today)
}

/// 千分位：`28665` → `28,665`。
pub(super) fn thousands(n: i64) -> String {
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

/// 两个作答窗口的本地聚合结果，外加近 7 日出现过的题（用于模块覆盖）。
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct AttemptStats {
    pub(super) day_total: i64,
    pub(super) day_right: i64,
    pub(super) week_total: i64,
    pub(super) week_right: i64,
    pub(super) week_questions: Vec<RecordId>,
}

/// 近 24 小时 / 近 7 日两个窗口的题量与正确数。
pub(super) fn window_stats(attempts: &[AttemptRow], now: DateTime<Utc>) -> AttemptStats {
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
pub(super) struct ReviewPanel {
    pub(super) total: i64,
    pub(super) due: i64,
    pub(super) learning: i64,
    pub(super) review: i64,
    pub(super) graduated: i64,
    pub(super) suspended: i64,
    pub(super) ease_sum: f64,
    pub(super) wrong_sum: i64,
    pub(super) wrong_questions: Vec<RecordId>,
}

impl ReviewPanel {
    pub(super) fn from_rows(rows: &[ReviewRow], now: DateTime<Utc>) -> Self {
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
    pub(super) fn avg_ease(&self) -> Option<f64> {
        if self.total > 0 {
            Some(self.ease_sum / self.total as f64)
        } else {
            None
        }
    }
}

/// 平均 ease 的展示：两位小数；没有条目时 `—`。
pub(super) fn fmt_ease(value: Option<f64>) -> String {
    match value {
        Some(ease) => format!("{ease:.2}"),
        None => "—".to_string(),
    }
}

/// 已交卷套卷的合计。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct PaperTotals {
    pub(super) count: i64,
    pub(super) answered: i64,
    pub(super) correct: i64,
}

/// 交卷会话的累计：份数 + 作答数 + 正确数（会话计数为负时按 0 计）。
pub(super) fn paper_totals(rows: &[PaperRow]) -> PaperTotals {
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
pub(super) fn wrong_by_module(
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

pub(super) fn top_module(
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
pub(super) fn distinct_module_count(
    questions: &[RecordId],
    modules: &BTreeMap<String, String>,
) -> usize {
    questions
        .iter()
        .filter_map(|question| modules.get(&rid_key(question)))
        .collect::<BTreeSet<&String>>()
        .len()
}

/// 本地时区「今天零点」对应的 UTC 时刻；折算失败时退回 `now`。
pub(super) fn local_day_start_utc(now: DateTime<Utc>) -> DateTime<Utc> {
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
pub(super) fn last_days(attempts: &[AttemptRow], now: DateTime<Utc>, days: usize) -> Vec<DayCount> {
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
pub(super) fn module_stats(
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

/// 热力表的一格：0 题用 `·`，其余按最热值四等分取 `░▒▓█`
pub(super) fn heat_cell(count: i64, max: i64) -> char {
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
pub(super) fn heat_rows(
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
pub(super) struct MonthBucket {
    pub(super) label: String,
    pub(super) total: i64,
    pub(super) correct: i64,
}

/// 近 `months` 个月（含当月）的作答量，按时间升序；当月按 `today` 对齐。
pub(super) fn monthly_buckets(
    attempts: &[AttemptRow],
    today: &str,
    months: usize,
) -> Vec<MonthBucket> {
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
pub(super) fn month_labels(today: &str, months: usize) -> Vec<String> {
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
pub(super) fn shift_month(year: i32, month: u32, delta: i32) -> (i32, u32) {
    let zero_based = year * 12 + (month as i32 - 1) + delta;
    (zero_based.div_euclid(12), (zero_based.rem_euclid(12) + 1) as u32)
}

/// 火花线：按当日题量相对最大值映射到 ▁…█；全 0 返回空串（调用方跳过这一行）
pub(super) fn sparkline(counts: &[i64]) -> String {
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
