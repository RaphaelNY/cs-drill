//! `review` 的 SM-2 调度：四档状态机（纯函数）+ `review_item` 落库。
//!
//! 档位规则与状态判定见 [`crate::review`] 的模块文档；这里只负责算与写。

use crate::db::{self, Db};
use anyhow::{Context, Result};
use chrono::{Duration, Utc};
use surrealdb::engine::any::Any;
use surrealdb::types::{Datetime, RecordId, SurrealValue};
use surrealdb::Surreal;

/// ease 初值
const EASE_START: f64 = 2.5;
/// ease 下限，低于它遗忘惩罚不再生效
const EASE_MIN: f64 = 1.3;
/// ease 上限
const EASE_MAX: f64 = 3.0;
/// 间隔上限：一年
const INTERVAL_MAX_DAYS: f64 = 365.0;
/// again 的重学间隔：10 分钟
const AGAIN_SECS: i64 = 600;
/// 毕业门槛：间隔
const GRADUATION_DAYS: f64 = 60.0;
/// 毕业门槛：连续成功次数
const GRADUATION_REPETITIONS: i64 = 5;
/// 一天的秒数（间隔 ↔ 秒）
const SECS_PER_DAY: f64 = 86_400.0;

const STATE_NEW: &str = "new";
const STATE_LEARNING: &str = "learning";
const STATE_REVIEW: &str = "review";
const STATE_GRADUATED: &str = "graduated";
const STATE_SUSPENDED: &str = "suspended";

/// 复习反馈四档。`again` 是"没记住"，`hard` / `good` / `easy` 是"记住了、但强度不同"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grade {
    Again,
    Hard,
    Good,
    Easy,
}

impl Grade {
    /// 数据库 `last_result` / `attempt.review_grade` 的字符串值
    pub fn as_str(&self) -> &'static str {
        match self {
            Grade::Again => "again",
            Grade::Hard => "hard",
            Grade::Good => "good",
            Grade::Easy => "easy",
        }
    }
}

/// 解析反馈输入：`a`/`again`/`1`、`h`/`hard`/`2`、`g`/`good`/`3`、`e`/`easy`/`4`。
/// 空串由调用方映射成默认建议，这里返回 `None`。
pub fn parse_grade(s: &str) -> Option<Grade> {
    match s.trim().to_ascii_lowercase().as_str() {
        "a" | "again" | "1" => Some(Grade::Again),
        "h" | "hard" | "2" => Some(Grade::Hard),
        "g" | "good" | "3" => Some(Grade::Good),
        "e" | "easy" | "4" => Some(Grade::Easy),
        _ => None,
    }
}

/// 一题的 SM-2 调度状态（纯内存表示）。
///
/// `due_in_secs` 是相对"现在"的到期秒数——纯函数不读时钟，写库时才换算成绝对时间。
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewState {
    pub state: String,
    pub ease: f64,
    pub interval_days: f64,
    pub repetitions: i64,
    pub lapses: i64,
    pub due_in_secs: i64,
}

/// 从未复习过的题：`new`、ease 2.5、立即到期。
pub fn initial_state() -> ReviewState {
    ReviewState {
        state: STATE_NEW.to_string(),
        ease: EASE_START,
        interval_days: 0.0,
        repetitions: 0,
        lapses: 0,
        due_in_secs: 0,
    }
}

/// 按四档规则从旧状态推出新状态（纯函数，不访问数据库与时钟）。
///
/// 间隔分两段算：`prev.interval_days < 1.0`（`new` 的 0 与 `again` 的 10 分钟）是学习
/// 阶段，不走 ease 乘法——`good` 直接回 1 天、`easy` 2 天、`hard` 停在 10 分钟；复习阶段
/// 才按 SM-2 的乘法增长。`prev.state == "suspended"` 时状态维持挂起，但 ease / 间隔 /
/// 到期时间照常更新。
pub fn schedule(prev: &ReviewState, grade: Grade) -> ReviewState {
    let ease = match grade {
        Grade::Again => clamp_ease(prev.ease - 0.20),
        Grade::Hard => clamp_ease(prev.ease - 0.15),
        Grade::Good => clamp_ease(prev.ease),
        Grade::Easy => clamp_ease(prev.ease + 0.15),
    };
    let repetitions = match grade {
        Grade::Again => 0,
        Grade::Hard | Grade::Good | Grade::Easy => prev.repetitions + 1,
    };
    let lapses = match grade {
        Grade::Again => prev.lapses + 1,
        Grade::Hard | Grade::Good | Grade::Easy => prev.lapses,
    };
    // 学习阶段：遗忘后的 10 分钟量级不乘 ease，否则要连对多次才回到"天"级。
    let learning_phase = prev.interval_days < 1.0;
    let again_interval = AGAIN_SECS as f64 / SECS_PER_DAY;
    let interval_days = match grade {
        Grade::Again => again_interval,
        Grade::Hard => {
            if learning_phase {
                prev.interval_days.max(again_interval)
            } else {
                (prev.interval_days * 1.2).max(1.0)
            }
        }
        Grade::Good => {
            if learning_phase {
                1.0
            } else {
                prev.interval_days * ease
            }
        }
        Grade::Easy => {
            if learning_phase {
                2.0
            } else {
                prev.interval_days * ease * 1.35
            }
        }
    }
    .min(INTERVAL_MAX_DAYS);

    let next_state = if grade == Grade::Again {
        STATE_LEARNING
    } else if interval_days >= GRADUATION_DAYS && repetitions >= GRADUATION_REPETITIONS {
        STATE_GRADUATED
    } else if interval_days >= 1.0 {
        STATE_REVIEW
    } else {
        STATE_LEARNING
    };
    let state = if prev.state == STATE_SUSPENDED {
        STATE_SUSPENDED
    } else {
        next_state
    };

    ReviewState {
        state: state.to_string(),
        ease,
        interval_days,
        repetitions,
        lapses,
        due_in_secs: due_secs(interval_days),
    }
}

/// 练习 / 套卷自动评分：对 → `good`，错 → `again`。
pub fn auto_grade(correct: bool) -> Grade {
    if correct {
        Grade::Good
    } else {
        Grade::Again
    }
}

/// 人读的间隔文案：`10 分钟` / `12 小时` / `1 天` / `3 周` / `2 个月`。
pub fn format_interval(days: f64) -> String {
    let days = if days.is_finite() && days > 0.0 {
        days
    } else {
        0.0
    };
    let minutes = days * 24.0 * 60.0;
    if minutes < 60.0 {
        return format!("{} 分钟", minutes.round().max(1.0) as i64);
    }
    if days < 1.0 {
        return format!("{} 小时", (minutes / 60.0).round().max(1.0) as i64);
    }
    if days < 7.0 {
        return format!("{} 天", trim_float(days, 1));
    }
    if days < 30.0 {
        return format!("{} 周", (days / 7.0).round().max(1.0) as i64);
    }
    format!("{} 个月", (days / 30.0).round().max(1.0) as i64)
}

fn clamp_ease(ease: f64) -> f64 {
    ease.clamp(EASE_MIN, EASE_MAX)
}

fn due_secs(interval_days: f64) -> i64 {
    (interval_days * SECS_PER_DAY).round() as i64
}

/// 保留至多 `decimals` 位小数并去掉尾随 0：`2.50` → `2.5`，`1.0` → `1`。
pub(super) fn trim_float(value: f64, decimals: usize) -> String {
    let mut text = format!("{value:.decimals$}");
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    text
}

/// 从库里读出的调度状态投影（不含 id 等展示字段）。
#[derive(Debug, SurrealValue)]
struct StoredState {
    state: String,
    ease: f64,
    interval_days: f64,
    repetitions: i64,
    lapses: i64,
}

impl StoredState {
    fn into_review_state(self) -> ReviewState {
        ReviewState {
            state: self.state,
            ease: self.ease,
            interval_days: self.interval_days,
            repetitions: self.repetitions,
            lapses: self.lapses,
            due_in_secs: 0,
        }
    }
}

pub(super) async fn load_state_on(
    client: &Surreal<Any>,
    question: &RecordId,
) -> Result<Option<StoredState>> {
    let rows: Vec<StoredState> = client
        .query(
            "SELECT state, ease, interval_days, repetitions, lapses FROM review_item \
             WHERE question = $question LIMIT 1",
        )
        .bind(("question", question.clone()))
        .await?
        .take(0)?;
    Ok(rows.into_iter().next())
}

pub(super) async fn apply_grade_on(
    client: &Surreal<Any>,
    question: &RecordId,
    grade: Grade,
    device_id: &str,
    bump_wrong: bool,
) -> Result<ReviewState> {
    let prev = match load_state_on(client, question).await? {
        Some(stored) => stored.into_review_state(),
        None => initial_state(),
    };
    let next = schedule(&prev, grade);
    let due = Utc::now()
        + Duration::try_seconds(next.due_in_secs).context("复习间隔超出可表示的时间范围")?;
    // 确定性 id：review_item:⟨db::rid_key(question)⟩；UPSERT 保证重复写入不产生第二条。
    client
        .query(
            "UPSERT type::record('review_item', string::concat(type::string($auth.id ?? 'root'), ':', $key)) SET \
                question = $question, state = $state, ease = $ease, \
                interval_days = $interval_days, repetitions = $repetitions, lapses = $lapses, \
                due_at = $due_at, last_reviewed_at = time::now(), last_result = $grade, owner = $auth.id, \
                wrong_count = (wrong_count ?? 0) + $bump, device_id = $device_id, \
                created_at = created_at ?? time::now(), updated_at = time::now()",
        )
        .bind(("key", db::rid_key(question)))
        .bind(("question", question.clone()))
        .bind(("state", next.state.clone()))
        .bind(("ease", next.ease))
        .bind(("interval_days", next.interval_days))
        .bind(("repetitions", next.repetitions))
        .bind(("lapses", next.lapses))
        .bind(("due_at", Datetime::from(due)))
        .bind(("grade", grade.as_str().to_string()))
        .bind(("bump", if bump_wrong { 1_i64 } else { 0_i64 }))
        .bind(("device_id", device_id.to_string()))
        .await?
        .check()?;
    Ok(next)
}

pub(super) async fn on_practice_answer_on(
    client: &Surreal<Any>,
    question: &RecordId,
    correct: bool,
    device_id: &str,
) -> Result<()> {
    apply_grade_on(client, question, auto_grade(correct), device_id, !correct).await?;
    Ok(())
}

/// 写入一次复习评分，返回算好的新状态。
///
/// `bump_wrong` 为真时 `wrong_count` 加一（错题本口径）；它与 `lapses` 无关。
pub async fn apply_grade(
    db: &Db,
    question: &RecordId,
    grade: Grade,
    device_id: &str,
    bump_wrong: bool,
) -> anyhow::Result<ReviewState> {
    apply_grade_on(db.client(), question, grade, device_id, bump_wrong).await
}

/// 练习 / 套卷作答后的自动评分：只更新调度状态，不写 `attempt`。
pub async fn on_practice_answer(
    db: &Db,
    question: &RecordId,
    correct: bool,
    device_id: &str,
) -> anyhow::Result<()> {
    on_practice_answer_on(db.client(), question, correct, device_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 百分数比较用整数：`2.5` → `250`，避免浮点断言。
    fn cents(value: f64) -> i64 {
        (value * 100.0).round() as i64
    }

    fn state(
        ease: f64,
        interval_days: f64,
        repetitions: i64,
        lapses: i64,
        name: &str,
    ) -> ReviewState {
        ReviewState {
            state: name.to_string(),
            ease,
            interval_days,
            repetitions,
            lapses,
            due_in_secs: 0,
        }
    }

    // ---------------- 纯逻辑 ----------------

    #[test]
    fn initial_state_is_new_with_default_ease() {
        let s = initial_state();
        assert_eq!(s.state, "new");
        assert_eq!(cents(s.ease), 250);
        assert_eq!(cents(s.interval_days), 0);
        assert_eq!(s.repetitions, 0);
        assert_eq!(s.lapses, 0);
        assert_eq!(s.due_in_secs, 0);
    }

    #[test]
    fn grade_as_str_covers_four_levels_and_parse_round_trips() {
        assert_eq!(Grade::Again.as_str(), "again");
        assert_eq!(Grade::Hard.as_str(), "hard");
        assert_eq!(Grade::Good.as_str(), "good");
        assert_eq!(Grade::Easy.as_str(), "easy");
        for grade in [Grade::Again, Grade::Hard, Grade::Good, Grade::Easy] {
            assert_eq!(parse_grade(grade.as_str()), Some(grade));
        }
    }

    #[test]
    fn parse_grade_accepts_all_aliases_and_rejects_junk() {
        assert_eq!(parse_grade("a"), Some(Grade::Again));
        assert_eq!(parse_grade("again"), Some(Grade::Again));
        assert_eq!(parse_grade("1"), Some(Grade::Again));
        assert_eq!(parse_grade("H"), Some(Grade::Hard));
        assert_eq!(parse_grade("hard"), Some(Grade::Hard));
        assert_eq!(parse_grade("2"), Some(Grade::Hard));
        assert_eq!(parse_grade(" g "), Some(Grade::Good));
        assert_eq!(parse_grade("good"), Some(Grade::Good));
        assert_eq!(parse_grade("3"), Some(Grade::Good));
        assert_eq!(parse_grade("e"), Some(Grade::Easy));
        assert_eq!(parse_grade("easy"), Some(Grade::Easy));
        assert_eq!(parse_grade("4"), Some(Grade::Easy));

        assert_eq!(parse_grade(""), None);
        assert_eq!(parse_grade("   "), None);
        assert_eq!(parse_grade("x"), None);
        assert_eq!(parse_grade("5"), None);
        assert_eq!(parse_grade("againish"), None);
    }

    #[test]
    fn each_grade_from_initial_follows_the_rules() {
        let fresh = initial_state();

        let again = schedule(&fresh, Grade::Again);
        assert_eq!(again.state, "learning");
        assert_eq!(cents(again.ease), 230);
        assert_eq!(again.repetitions, 0);
        assert_eq!(again.lapses, 1);
        assert_eq!(again.due_in_secs, 600);

        // 学习阶段的 hard 停在 10 分钟（不再直接给 1 天）
        let hard = schedule(&fresh, Grade::Hard);
        assert_eq!(hard.state, "learning");
        assert_eq!(cents(hard.ease), 235);
        assert_eq!(hard.repetitions, 1);
        assert_eq!(hard.lapses, 0);
        assert_eq!(hard.due_in_secs, 600);
        assert_eq!((hard.interval_days * 86_400.0).round() as i64, 600);

        let good = schedule(&fresh, Grade::Good);
        assert_eq!(good.state, "review");
        assert_eq!(cents(good.ease), 250);
        assert_eq!(good.repetitions, 1);
        assert_eq!(cents(good.interval_days), 100);
        assert_eq!(good.due_in_secs, 86_400);

        let easy = schedule(&fresh, Grade::Easy);
        assert_eq!(easy.state, "review");
        assert_eq!(cents(easy.ease), 265);
        assert_eq!(easy.repetitions, 1);
        assert_eq!(cents(easy.interval_days), 200);
        assert_eq!(easy.due_in_secs, 172_800);
    }

    #[test]
    fn new_item_first_good_is_one_day() {
        let s = schedule(&initial_state(), Grade::Good);
        assert_eq!(cents(s.interval_days), 100);
        assert_eq!(s.due_in_secs, 86_400);
        assert_eq!(s.state, "review");
        assert_eq!(cents(s.ease), 250);
        assert_eq!(s.repetitions, 1);
        assert_eq!(s.lapses, 0);
    }

    #[test]
    fn learning_phase_good_graduates_to_one_day() {
        // 线上复现路径：练习答错 → again（10 分钟）→ 复习答对取默认 good
        let after_again = schedule(&initial_state(), Grade::Again);
        assert!(after_again.interval_days < 1.0, "10 分钟仍属学习阶段");

        let s = schedule(&after_again, Grade::Good);
        assert_eq!(cents(s.interval_days), 100, "学习阶段 good 直接回 1 天");
        assert_eq!(s.due_in_secs, 86_400);
        assert_eq!(s.state, "review");
        assert_eq!(cents(s.ease), 230, "good 不动 ease");
        assert_eq!(s.repetitions, 1);
        assert_eq!(s.lapses, 1, "good 不清 lapses");
    }

    #[test]
    fn learning_phase_easy_jumps_to_two_days() {
        let after_again = schedule(&initial_state(), Grade::Again);
        let s = schedule(&after_again, Grade::Easy);
        assert_eq!(cents(s.interval_days), 200, "学习阶段 easy 直接给 2 天");
        assert_eq!(s.due_in_secs, 172_800);
        assert_eq!(s.state, "review");
        assert_eq!(cents(s.ease), 245);
        assert_eq!(s.repetitions, 1);
    }

    #[test]
    fn learning_phase_hard_stays_at_ten_minutes() {
        // new 的 0 与 again 的 10 分钟都停在 10 分钟，只扣 ease
        let from_new = schedule(&initial_state(), Grade::Hard);
        assert_eq!(from_new.due_in_secs, 600);
        assert_eq!((from_new.interval_days * 86_400.0).round() as i64, 600);
        assert_eq!(from_new.state, "learning");
        assert_eq!(cents(from_new.ease), 235);
        assert_eq!(from_new.repetitions, 1);

        let after_again = schedule(&initial_state(), Grade::Again);
        let from_again = schedule(&after_again, Grade::Hard);
        assert_eq!(from_again.due_in_secs, 600);
        assert_eq!(from_again.state, "learning");
        assert_eq!(cents(from_again.ease), 215);
        assert_eq!(from_again.repetitions, 1);
    }

    #[test]
    fn review_phase_keeps_sm2_multiplication_from_one_day() {
        // 边界：正好 1 天已属复习阶段，仍按 ease 乘法增长
        let prev = state(2.5, 1.0, 1, 0, "review");
        assert_eq!(cents(schedule(&prev, Grade::Hard).interval_days), 120);
        assert_eq!(cents(schedule(&prev, Grade::Good).interval_days), 250);

        let easy = schedule(&prev, Grade::Easy);
        assert_eq!(cents(easy.ease), 265);
        assert_eq!(cents(easy.interval_days), 358);
    }

    #[test]
    fn growing_intervals_use_previous_interval_and_ease() {
        let prev = state(2.5, 10.0, 3, 0, "review");

        let hard = schedule(&prev, Grade::Hard);
        assert_eq!(cents(hard.interval_days), 1200);

        let good = schedule(&prev, Grade::Good);
        assert_eq!(cents(good.interval_days), 2500);

        let easy = schedule(&prev, Grade::Easy);
        assert_eq!(cents(easy.ease), 265);
        assert_eq!(cents(easy.interval_days), 3578);
        assert_eq!(easy.repetitions, 4);
    }

    #[test]
    fn ease_is_clamped_between_1_3_and_3_0() {
        let low = state(1.35, 1.0, 1, 0, "learning");
        assert_eq!(cents(schedule(&low, Grade::Again).ease), 130);
        assert_eq!(cents(schedule(&low, Grade::Hard).ease), 130);

        let high = state(2.95, 1.0, 1, 0, "review");
        assert_eq!(cents(schedule(&high, Grade::Easy).ease), 300);

        // 间隔用钳位后的 ease 计算：10 × 3.0 × 1.35 = 40.5
        let boosted = schedule(&state(2.95, 10.0, 4, 0, "review"), Grade::Easy);
        assert_eq!(cents(boosted.ease), 300);
        assert_eq!(cents(boosted.interval_days), 4050);
    }

    #[test]
    fn interval_is_capped_at_365_days() {
        let good = schedule(&state(2.5, 300.0, 6, 0, "graduated"), Grade::Good);
        assert_eq!(cents(good.interval_days), 36_500);
        assert_eq!(good.due_in_secs, 365 * 86_400);
        assert_eq!(good.state, "graduated");

        let hard = schedule(&state(2.5, 350.0, 6, 0, "graduated"), Grade::Hard);
        assert_eq!(cents(hard.interval_days), 36_500);

        let easy = schedule(&state(2.5, 300.0, 6, 0, "graduated"), Grade::Easy);
        assert_eq!(cents(easy.interval_days), 36_500);
    }

    #[test]
    fn graduation_needs_60_days_and_5_repetitions() {
        // 59 天、第 5 次：还差一天，不毕业
        let below = schedule(&state(2.5, 23.6, 4, 0, "review"), Grade::Good);
        assert_eq!(below.repetitions, 5);
        assert_eq!(cents(below.interval_days), 5900);
        assert_eq!(below.state, "review");

        // 60 天、第 5 次：毕业
        let hit = schedule(&state(2.5, 50.0, 4, 0, "review"), Grade::Hard);
        assert_eq!(hit.repetitions, 5);
        assert_eq!(cents(hit.interval_days), 6000);
        assert_eq!(hit.state, "graduated");

        // 60 天但只到第 4 次：不毕业
        let few = schedule(&state(2.5, 50.0, 3, 0, "review"), Grade::Hard);
        assert_eq!(few.repetitions, 4);
        assert_eq!(cents(few.interval_days), 6000);
        assert_eq!(few.state, "review");
    }

    #[test]
    fn again_demotes_review_to_learning_and_counts_lapse() {
        let prev = state(2.5, 10.0, 3, 1, "review");
        let s = schedule(&prev, Grade::Again);
        assert_eq!(s.state, "learning");
        assert_eq!(s.repetitions, 0);
        assert_eq!(s.lapses, 2);
        assert_eq!(cents(s.ease), 230);
        assert_eq!(s.due_in_secs, 600);
        assert_eq!((s.interval_days * 86_400.0).round() as i64, 600);
    }

    #[test]
    fn suspended_stays_suspended_but_keeps_scheduling() {
        let prev = state(2.5, 10.0, 3, 0, "suspended");

        let good = schedule(&prev, Grade::Good);
        assert_eq!(good.state, "suspended");
        assert_eq!(good.repetitions, 4);
        assert_eq!(cents(good.interval_days), 2500);

        let again = schedule(&prev, Grade::Again);
        assert_eq!(again.state, "suspended");
        assert_eq!(again.repetitions, 0);
        assert_eq!(again.lapses, 1);
        assert_eq!(again.due_in_secs, 600);
    }

    #[test]
    fn auto_grade_maps_correctness() {
        assert_eq!(auto_grade(true), Grade::Good);
        assert_eq!(auto_grade(false), Grade::Again);
    }

    #[test]
    fn format_interval_covers_minutes_hours_days_weeks_months() {
        assert_eq!(format_interval(0.0), "1 分钟");
        assert_eq!(format_interval(600.0 / 86_400.0), "10 分钟");
        assert_eq!(format_interval(0.5), "12 小时");
        assert_eq!(format_interval(1.0), "1 天");
        assert_eq!(format_interval(1.2), "1.2 天");
        assert_eq!(format_interval(2.0), "2 天");
        assert_eq!(format_interval(21.0), "3 周");
        assert_eq!(format_interval(60.0), "2 个月");
        assert_eq!(format_interval(365.0), "12 个月");
    }
}
