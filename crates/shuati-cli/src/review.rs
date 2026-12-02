//! M3 复习调度：SM-2 四档状态机（纯函数）、`review_item` 写库、`review` 交互流程。
//!
//! # 四档反馈
//!
//! 复习不只判对错，还允许用一行反馈覆盖记忆强度（产品决定，不是教科书 SM-2）：
//!
//! | 档位 | ease | repetitions | lapses | 学习阶段间隔（prev < 1 天） | 复习阶段间隔（prev ≥ 1 天） | state |
//! |---|---|---|---|---|---|---|
//! | `again` | −0.20 | 归零 | +1 | 10 分钟 | 10 分钟 | `learning` |
//! | `hard` | −0.15 | +1 | 不变 | `max(prev, 10 分钟)` | `max(1, prev×1.2)` 天 | 按间隔判定 |
//! | `good` | 不变 | +1 | 不变 | **1 天** | `prev×ease` | 按间隔判定 |
//! | `easy` | +0.15 | +1 | 不变 | **2 天** | `prev×ease×1.35` | 按间隔判定 |
//!
//! `ease` 初值 2.5，钳在 `[1.3, 3.0]`；`interval_days` 上限 365 天。状态判定：`again`
//! 一律回 `learning`；其余档位 `间隔 ≥ 60 天且 repetitions ≥ 5` 毕业（`graduated`）、
//! `间隔 ≥ 1 天` 进 `review`、再小仍为 `learning`。`suspended` 的条目允许被复习，但
//! 状态不会自动解除，只更新 ease / 间隔 / 到期时间。
//!
//! # 学习阶段与复习阶段分开算间隔
//!
//! 判据是 `prev.interval_days < 1.0`——`new` 的 0 与 `again` 打回的 10 分钟都算学习阶段。
//! 学习阶段**不按 ease 乘法增长**：`good` 直接给 1 天、`easy` 给 2 天、`hard` 停在
//! 10 分钟，遗忘后一次答对就能回到"天"级。否则 `10 分钟 × ease` 会让队列在 10 分钟
//! 量级反复轰炸（10min → 23min → 53min → 2h → …），要连对六次才见到 1 天。
//! 只有复习阶段（prev ≥ 1 天）才走 SM-2 的乘法增长。
//!
//! # 纯函数不读时钟
//!
//! [`schedule`] 只看传入的 [`ReviewState`]，结果里的 `due_in_secs` 是相对"现在"的秒数；
//! 落库由 [`apply_grade`] 换算成 `due_at`。四档规则因此可以穷举单测，不受运行时刻影响。
//!
//! # 与练习 / 套卷自动评分的关系
//!
//! 练习与套卷答完一题后调用 [`on_practice_answer`]：对 → `good`，错 → `again` 且
//! `wrong_count` 加一。它只更新调度、不写 `attempt`——作答记录由调用方按自己的
//! `mode` 写（套卷只把答错的题送进来，是刻意的不对称）。`wrong_count`（累计答错次数，
//! 错题本口径）与 `lapses`（SM-2 遗忘次数，仅 `again` 累加）是两个字段，不可混用。
//!
//! # 确定性 id 与会话
//!
//! 一题一条 `review_item`，id 由题目派生：`review_item:⟨db::rid_key(question)⟩`
//! （即 `review_item:⟨question:abc⟩`），写入用 `UPSERT`，两端各建一次也只会落到同一条
//! 记录，同步与幂等都靠它。`review` 流程会建一条
//! `practice_session(mode='review', order_mode='sequential')`，每题写一条
//! `attempt(mode='review', review_grade=…)`：`q` 退出把会话置 `abandoned`，`s` 跳过
//! 不写任何记录（跳过不等于遗忘）。`cursor` 是"下一题下标"，每答完 / 跳过一个题写回一次。
//!
//! 答题那一行还支持收藏与笔记元命令：`f` 收藏/取消、`n 文本` / `笔记 文本` 记笔记、
//! 单独 `n` 清空。解析与落库全部交给 `note::handle_answer_meta`；返回"已消费"时只重问
//! 同一题——不写 `attempt`、不动 SM-2 调度、不推进 `cursor`、不计入答题数。
//!
//! Schema 约束见 `migrations/shuati/0002_m2_m3_m4.surql`（`review_item` / `attempt` /
//! `practice_session` 三张 SCHEMAFULL 表）。

use crate::db::{self, Db};
use crate::domain::{self, AnswerInput};
use crate::ui;
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Local, Utc};
use shuati_core::model::Question;
use std::io::{BufRead, Write};
use std::time::Instant;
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
/// `review` 默认复习多少题
const DEFAULT_QUEUE_LIMIT: usize = 20;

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
fn trim_float(value: f64, decimals: usize) -> String {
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

/// 到期复习队列的一行（供流程展示）。
#[derive(Debug, Clone, SurrealValue)]
pub struct DueItem {
    /// `review_item` 记录 id
    pub id: RecordId,
    pub question: RecordId,
    pub state: String,
    pub ease: f64,
    pub interval_days: f64,
    pub repetitions: i64,
    pub lapses: i64,
    pub wrong_count: i64,
    pub due_at: Datetime,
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

/// `count()` 聚合结果行。
#[derive(Debug, SurrealValue)]
struct CountRow {
    total: i64,
}

/// 到期队列：未毕业、未挂起且已到期，按到期时间升序。
pub async fn due_items(db: &Db, limit: usize) -> anyhow::Result<Vec<DueItem>> {
    due_items_on(db.client(), limit).await
}

// ============================================================
// TUI 入口：复习队列的公开薄封装（只增不改，行内流程仍走 flow_on）
// ============================================================

/// 一次反馈定稿后的调度结果，用于状态行的「下次复习 …」。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NextReview {
    /// 距下次到期的秒数
    pub due_in_secs: i64,
    /// 间隔天数（SM-2 算出）
    pub interval_days: f64,
}

/// 取到期复习题（含题目内容）；题目记录已丢失的条目直接跳过。
pub async fn queue(db: &Db, limit: usize) -> anyhow::Result<Vec<shuati_core::model::Question>> {
    let items = due_items_on(db.client(), limit).await?;
    let mut questions = Vec::with_capacity(items.len());
    for item in items {
        if let Some(question) = question_on(db.client(), &item.question).await? {
            questions.push(question);
        }
    }
    Ok(questions)
}

/// 建一条 `mode='review'` 的会话，返回会话 id。
pub async fn start_session(
    db: &Db,
    device_id: &str,
    questions: &[shuati_core::model::Question],
) -> anyhow::Result<RecordId> {
    let ids: Vec<RecordId> = questions.iter().filter_map(|q| q.id.clone()).collect();
    create_review_session_on(db.client(), device_id, &ids).await
}

/// 反馈定稿后落库：attempt（带 review_grade）→ SM-2 → 推进 cursor。
///
/// 顺序与行内 `flow_on` 一致：**先反馈、再落库**——这正是 review 与 drill 的语义差别。
#[allow(clippy::too_many_arguments)]
pub async fn submit(
    db: &Db,
    session: &RecordId,
    question: &RecordId,
    seq: usize,
    chosen: &[String],
    correct: bool,
    elapsed_ms: u64,
    device_id: &str,
    grade: Grade,
) -> anyhow::Result<NextReview> {
    create_attempt_on(
        db.client(),
        session,
        question,
        seq,
        chosen,
        correct,
        elapsed_ms,
        device_id,
        grade.as_str(),
    )
    .await?;
    let state = apply_grade_on(db.client(), question, grade, device_id, !correct).await?;
    advance_cursor_on(db.client(), session, seq + 1).await?;
    Ok(NextReview {
        due_in_secs: state.due_in_secs,
        interval_days: state.interval_days,
    })
}

/// 收尾会话（`finished` / `abandoned`），回填计数并记录用时。
pub async fn close(
    db: &Db,
    session: &RecordId,
    status: &str,
    answered: usize,
    correct: usize,
    elapsed_ms: u64,
) -> anyhow::Result<()> {
    close_session_on(db.client(), session, status, answered, correct, elapsed_ms).await
}

/// 到期题数（stats 用），口径与 [`due_items`] 一致。
pub async fn due_count(db: &Db) -> anyhow::Result<i64> {
    due_count_on(db.client()).await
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

/// `review [N]` 交互流程：到期队列 → 逐题作答 → 一行反馈 → 排下一次到期。
pub async fn flow(
    db: &Db,
    device_id: &str,
    args: &[String],
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    flow_on(db, device_id, args, input, out).await
}

// ---------------------------------------------------------------------------
// 以下为可离线单测的内部实现：统一接 `Surreal<Any>`，公开函数只负责从 `Db` 取客户端。
// ---------------------------------------------------------------------------

async fn due_items_on(client: &Surreal<Any>, limit: usize) -> Result<Vec<DueItem>> {
    let items: Vec<DueItem> = client
        .query(
            "SELECT id, question, state, ease, interval_days, repetitions, lapses, wrong_count, due_at \
             FROM review_item \
             WHERE state != 'graduated' AND state != 'suspended' AND due_at <= time::now() \
             ORDER BY due_at LIMIT $limit",
        )
        .bind(("limit", i64::try_from(limit).unwrap_or(i64::MAX)))
        .await?
        .take(0)?;
    Ok(items)
}

async fn due_count_on(client: &Surreal<Any>) -> Result<i64> {
    let rows: Vec<CountRow> = client
        .query(
            "SELECT count() AS total FROM review_item \
             WHERE state != 'graduated' AND state != 'suspended' AND due_at <= time::now() \
             GROUP ALL",
        )
        .await?
        .take(0)?;
    Ok(rows.first().map(|row| row.total).unwrap_or(0))
}

async fn load_state_on(client: &Surreal<Any>, question: &RecordId) -> Result<Option<StoredState>> {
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

async fn apply_grade_on(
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

async fn on_practice_answer_on(
    client: &Surreal<Any>,
    question: &RecordId,
    correct: bool,
    device_id: &str,
) -> Result<()> {
    apply_grade_on(client, question, auto_grade(correct), device_id, !correct).await?;
    Ok(())
}

async fn question_on(client: &Surreal<Any>, question: &RecordId) -> Result<Option<Question>> {
    Ok(client.select(question.clone()).await?)
}

async fn create_review_session_on(
    client: &Surreal<Any>,
    device_id: &str,
    questions: &[RecordId],
) -> Result<RecordId> {
    let created: Option<RecordId> = client
        .query(
            "CREATE practice_session CONTENT { \
                mode: 'review', status: 'active', title: $title, \
                order_mode: 'sequential', weighted: false, question_count: $count, \
                questions: $questions, cursor: 0, answered_count: 0, correct_count: 0, \
                started_at: time::now(), elapsed_ms: 0, device_id: $device_id, owner: $auth.id, \
                created_at: time::now(), updated_at: time::now() }",
        )
        .bind(("title", format!("复习 · {} 题", questions.len())))
        .bind(("count", questions.len() as i64))
        .bind(("questions", questions.to_vec()))
        .bind(("device_id", device_id.to_string()))
        .await?
        .take(0)?;
    created.context("创建复习会话失败：没有返回记录 id")
}

async fn close_session_on(
    client: &Surreal<Any>,
    session: &RecordId,
    status: &str,
    answered: usize,
    correct: usize,
    elapsed_ms: u64,
) -> Result<()> {
    client
        .query(
            "UPDATE $session_id SET status = $status, answered_count = $answered, \
             correct_count = $correct, elapsed_ms = $elapsed_ms, \
             finished_at = time::now(), updated_at = time::now()",
        )
        .bind(("session_id", session.clone()))
        .bind(("status", status.to_string()))
        .bind(("answered", answered as i64))
        .bind(("correct", correct as i64))
        .bind(("elapsed_ms", elapsed_ms as i64))
        .await?
        .check()?;
    Ok(())
}

/// 每处理完一题（作答或跳过）把 `cursor` 写回：`cursor` 是"下一题下标"。
/// 被元命令（收藏 / 笔记）消费的行不调用它，所以不会推进会话。
async fn advance_cursor_on(client: &Surreal<Any>, session: &RecordId, cursor: usize) -> Result<()> {
    client
        .query("UPDATE $session_id SET cursor = $cursor, updated_at = time::now()")
        .bind(("session_id", session.clone()))
        .bind(("cursor", cursor as i64))
        .await?
        .check()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn create_attempt_on(
    client: &Surreal<Any>,
    session: &RecordId,
    question: &RecordId,
    seq: usize,
    chosen: &[String],
    correct: bool,
    elapsed_ms: u64,
    device_id: &str,
    grade: &str,
) -> Result<()> {
    client
        .query(
            "CREATE attempt CONTENT { \
                question: $question, session: $session_id, mode: 'review', seq: $seq, \
                chosen: $chosen, correct: $correct, elapsed_ms: $elapsed_ms, \
                review_grade: $grade, answered_at: time::now(), device_id: $device_id, owner: $auth.id, \
                created_at: time::now(), updated_at: time::now() }",
        )
        .bind(("question", question.clone()))
        .bind(("session_id", session.clone()))
        .bind(("seq", seq as i64))
        .bind(("chosen", chosen.to_vec()))
        .bind(("correct", correct))
        .bind(("elapsed_ms", elapsed_ms as i64))
        .bind(("grade", grade.to_string()))
        .bind(("device_id", device_id.to_string()))
        .await?
        .check()?;
    Ok(())
}

async fn flow_on(
    db: &Db,
    device_id: &str,
    args: &[String],
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<()> {
    let client = db.client();
    let limit = args
        .first()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_QUEUE_LIMIT)
        .max(1);
    let total_due = due_count_on(client).await?;
    let items = if total_due > 0 {
        due_items_on(client, limit).await?
    } else {
        Vec::new()
    };
    if items.is_empty() {
        writeln!(
            out,
            "没有到期的复习题。答错过的题会在这里按 SM-2 间隔重新出现。"
        )?;
        return Ok(());
    }
    writeln!(
        out,
        "到期复习 {} 题（共 {} 题到期）",
        items.len(),
        total_due
    )?;

    let queue: Vec<RecordId> = items.iter().map(|item| item.question.clone()).collect();
    let session = create_review_session_on(client, device_id, &queue).await?;
    let started = Instant::now();
    let mut answered = 0usize;
    let mut correct_count = 0usize;

    for (seq, item) in items.iter().enumerate() {
        let Some(question) = question_on(client, &item.question).await? else {
            writeln!(
                out,
                "（题目 {} 加载失败，跳过）",
                db::rid_key(&item.question)
            )?;
            continue;
        };
        ui::show_question(out, seq + 1, items.len(), &question, &due_extra(item))?;

        let answer_started = Instant::now();
        let keys = match ask_answer(db, device_id, &item.question, input, out).await? {
            AnswerStep::Keys(keys) => keys,
            AnswerStep::Skip => {
                advance_cursor_on(client, &session, seq + 1).await?;
                continue;
            }
            AnswerStep::Quit => {
                abandon(client, &session, answered, correct_count, started, out).await?;
                return Ok(());
            }
        };
        let answer_elapsed_ms = answer_started.elapsed().as_millis() as u64;
        let is_correct = domain::grade(&question, &keys);
        let suggested = auto_grade(is_correct);
        ui::show_verdict(out, &question, &keys, is_correct)?;
        let Some(grade) = ask_grade(suggested, input, out)? else {
            abandon(client, &session, answered, correct_count, started, out).await?;
            return Ok(());
        };
        // 反馈定稿后再落 attempt，review_grade 就是真正选中的档位。
        create_attempt_on(
            client,
            &session,
            &item.question,
            seq,
            &keys,
            is_correct,
            answer_elapsed_ms,
            device_id,
            grade.as_str(),
        )
        .await?;
        let next = apply_grade_on(client, &item.question, grade, device_id, !is_correct).await?;
        let next_at =
            Local::now() + Duration::try_seconds(next.due_in_secs).unwrap_or_else(Duration::zero);
        writeln!(
            out,
            "下次复习：{}（{}）",
            format_interval(next.interval_days),
            next_at.format("%Y-%m-%d %H:%M")
        )?;
        advance_cursor_on(client, &session, seq + 1).await?;
        answered += 1;
        if is_correct {
            correct_count += 1;
        }
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    close_session_on(
        client,
        &session,
        "finished",
        answered,
        correct_count,
        elapsed_ms,
    )
    .await?;
    writeln!(
        out,
        "\n复习完成：{} 题 / 对 {} / 错 {} / 正确率 {:.1}%（用时 {} 秒）",
        answered,
        correct_count,
        answered - correct_count,
        ui::pct(correct_count as i64, answered as i64),
        elapsed_ms / 1000
    )?;
    Ok(())
}

/// 中途退出：会话置 `abandoned`，已判分的题早已落库。
async fn abandon(
    client: &Surreal<Any>,
    session: &RecordId,
    answered: usize,
    correct: usize,
    started: Instant,
    out: &mut impl Write,
) -> Result<()> {
    let elapsed_ms = started.elapsed().as_millis() as u64;
    close_session_on(client, session, "abandoned", answered, correct, elapsed_ms).await?;
    writeln!(out, "已退出复习（本次会话标记 abandoned）")?;
    Ok(())
}

/// 单题作答输入的结果
enum AnswerStep {
    Keys(Vec<String>),
    Skip,
    Quit,
}

/// 读一题的答案：非法输入重问同一题；EOF 视同退出。
/// 读一题的答案：先过收藏 / 笔记元命令（被消费就重问同一题，不推进队列、不写 attempt、
/// 不动调度）；非法输入重问同一题；EOF 视同退出。
async fn ask_answer(
    db: &Db,
    device_id: &str,
    question: &RecordId,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<AnswerStep> {
    loop {
        write!(out, "你的答案（字母，s 跳过，q 退出）> ")?;
        out.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Ok(AnswerStep::Quit);
        }
        // 元命令（f / n 文本 / 笔记 文本）由 note 模块解析并落库；被消费就重问同一题。
        if crate::note::handle_answer_meta(db, device_id, question, &line, out).await? {
            continue;
        }
        match domain::parse_answer_input(&line) {
            AnswerInput::Choices(keys) => return Ok(AnswerStep::Keys(keys)),
            AnswerInput::Skip => return Ok(AnswerStep::Skip),
            AnswerInput::Quit => return Ok(AnswerStep::Quit),
            AnswerInput::Invalid(msg) => writeln!(out, "{msg}，重试（s 跳过 / q 退出）")?,
        }
    }
}

/// 读四档反馈：回车取建议档；非法输入重问这一行；`None` 表示 EOF（调用方按退出处理）。
fn ask_grade(
    suggested: Grade,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> std::io::Result<Option<Grade>> {
    loop {
        write!(
            out,
            "反馈 [a]gain / [h]ard / [g]ood / [e]asy（回车默认 {}）> ",
            suggested.as_str()
        )?;
        out.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(Some(suggested));
        }
        match parse_grade(trimmed) {
            Some(grade) => return Ok(Some(grade)),
            None => writeln!(
                out,
                "无法识别的反馈，重试（a / h / g / e，回车默认 {}）",
                suggested.as_str()
            )?,
        }
    }
}

/// 题面行里的调度摘要：` · 到期 2 天前 · ease 2.5 · 连对 3`
fn due_extra(item: &DueItem) -> String {
    let due: DateTime<Utc> = item.due_at.into();
    let overdue_secs = Utc::now().signed_duration_since(due).num_seconds();
    format!(
        " · {} · ease {} · 连对 {}",
        due_label(overdue_secs),
        trim_float(item.ease, 2),
        item.repetitions
    )
}

/// 逾期多久到期：刚到期显示"已到期"，更久则"到期 N 分钟/小时/天前"。
fn due_label(overdue_secs: i64) -> String {
    if overdue_secs < 60 {
        return "已到期".to_string();
    }
    let minutes = overdue_secs / 60;
    if minutes < 60 {
        return format!("到期 {minutes} 分钟前");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("到期 {hours} 小时前");
    }
    format!("到期 {} 天前", hours / 24)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::io::Cursor;
    use surrealdb::engine::any::Any;
    use surrealdb::types::{Datetime, RecordId, SurrealValue};
    use surrealdb::Surreal;

    /// 线上 v2 schema 的原文；内存库跑一遍，保证 SQL 与 SCHEMAFULL 约束一致。
    const MIGRATION_V2: &str = include_str!("../../../migrations/shuati/0002_m2_m3_m4.surql");
    /// 多用户：owner 字段（写入要带 owner，测试库也得有这张表结构）
    const MIGRATION_V4: &str = include_str!("../../../migrations/shuati/0004_auth.surql");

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

    // ---------------- 数据库薄层（内存库 + 真实 v2 schema） ----------------

    #[derive(Debug, SurrealValue)]
    struct ReviewRow {
        state: String,
        ease: f64,
        interval_days: f64,
        repetitions: i64,
        lapses: i64,
        wrong_count: i64,
        last_result: Option<String>,
        device_id: Option<String>,
        due_at: Datetime,
    }

    #[derive(Debug, SurrealValue)]
    struct SessionRow {
        mode: String,
        status: String,
        title: Option<String>,
        order_mode: String,
        weighted: bool,
        question_count: i64,
        answered_count: i64,
        correct_count: i64,
        cursor: i64,
        elapsed_ms: i64,
        questions: Vec<RecordId>,
    }

    #[derive(Debug, SurrealValue)]
    struct AttemptRow {
        mode: String,
        review_grade: Option<String>,
        correct: bool,
        seq: Option<i64>,
        chosen: Vec<String>,
    }

    /// 内存库：M1（question/meta）+ v2 schema。
    async fn test_client() -> Surreal<Any> {
        let client = surrealdb::engine::any::connect("mem://")
            .await
            .expect("内存引擎可用");
        client
            .use_ns("shuati")
            .use_db("m3_review_test")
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
            .query(MIGRATION_V4)
            .await
            .expect("v4 schema 应用失败")
            .check()
            .expect("v4 schema 无错误");
        client
    }

    /// 真实 `Db`：流程层要调 `note` 的公开 API（形参是 `&Db`），而内存引擎无法 signin，
    /// 所以用临时 surrealkv 库 + root 用户（`paper` 的测试同一套路）。用完记得
    /// `drop(db)` 再删目录。
    async fn test_db(tag: &str) -> (Db, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("shuati-review-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let url = format!("surrealkv://{}", dir.display());
        {
            let boot = surrealdb::engine::any::connect(&url)
                .await
                .expect("打开临时嵌入库失败");
            boot.use_ns("shuati")
                .use_db("m3_review_test")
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
            match crate::db::connect(&url, "shuati", "m3_review_test", "root", "testpw", crate::config::AuthMode::Root, "account").await {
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
        // 只建表、不套 v2 SCHEMAFULL：流程测试要的是行为；"SQL 与 v2 schema 一致"
        // 由内存库那批测试覆盖（SCHEMAFULL 下逐字段校验）。
        // 注意：SQL 的 BEGIN/COMMIT 包 DDL 在嵌入引擎上会丢事务（不报错但表不存在），
        // 所以这里逐条执行 DEFINE，不包事务。
        db.client()
            .query(
                "DEFINE TABLE IF NOT EXISTS question SCHEMALESS; \
                 DEFINE TABLE IF NOT EXISTS review_item SCHEMALESS; \
                 DEFINE TABLE IF NOT EXISTS attempt SCHEMALESS; \
                 DEFINE TABLE IF NOT EXISTS practice_session SCHEMALESS; \
                 DEFINE TABLE IF NOT EXISTS note SCHEMALESS;",
            )
            .await
            .expect("建表失败")
            .check()
            .expect("建表失败");
        (db, dir)
    }

    #[derive(Debug, SurrealValue)]
    struct NoteProbe {
        favorite: bool,
        content: String,
    }

    async fn note_row(client: &Surreal<Any>, question: &RecordId) -> Option<NoteProbe> {
        let rows: Vec<NoteProbe> = client
            .query("SELECT favorite, content FROM note WHERE question = $question")
            .bind(("question", question.clone()))
            .await
            .expect("查 note 失败")
            .take(0)
            .expect("解析 note 失败");
        rows.into_iter().next()
    }

    async fn seed_question(client: &Surreal<Any>, key: &str) -> RecordId {
        client
            .query(
                "CREATE type::record('question', $key) CONTENT { \
                    module: '数量关系', qtype: 'single', stem: '<p>1 + 1 = ?</p>', \
                    options: [{ key: 'A', text: '2' }, { key: 'B', text: '3' }], \
                    answer: ['A'], sources: [], weight: 1, tags: [], images: [], \
                    hash: $key, dup_candidates: [] }",
            )
            .bind(("key", key.to_string()))
            .await
            .expect("建题失败")
            .check()
            .expect("建题语句无错误");
        RecordId::new("question", key.to_string())
    }

    /// 把到期时间推到 `hours` 小时前，模拟"已到期"。
    async fn push_due_into_past(client: &Surreal<Any>, question: &RecordId, hours: i64) {
        let past = Datetime::from(Utc::now() - Duration::try_hours(hours).expect("小时时长合法"));
        client
            .query("UPDATE review_item SET due_at = $due WHERE question = $question")
            .bind(("due", past))
            .bind(("question", question.clone()))
            .await
            .expect("改到期时间失败")
            .check()
            .expect("改到期时间语句无错误");
    }

    async fn review_row(client: &Surreal<Any>, question: &RecordId) -> ReviewRow {
        let rows: Vec<ReviewRow> = client
            .query(
                "SELECT state, ease, interval_days, repetitions, lapses, wrong_count, \
                 last_result, device_id, due_at FROM review_item WHERE question = $question",
            )
            .bind(("question", question.clone()))
            .await
            .expect("查 review_item 失败")
            .take(0)
            .expect("解析 review_item 失败");
        assert_eq!(rows.len(), 1, "一题一条 review_item");
        rows.into_iter().next().expect("review_item 行")
    }

    async fn review_item_count(client: &Surreal<Any>) -> i64 {
        let rows: Vec<CountRow> = client
            .query("SELECT count() AS total FROM review_item GROUP ALL")
            .await
            .expect("数 review_item 失败")
            .take(0)
            .expect("解析 review_item 计数失败");
        rows.first().map(|row| row.total).unwrap_or(0)
    }

    async fn sessions_of(client: &Surreal<Any>) -> Vec<SessionRow> {
        client
            .query(
                "SELECT mode, status, title, order_mode, weighted, question_count, \
                 answered_count, correct_count, cursor, elapsed_ms, questions \
                 FROM practice_session",
            )
            .await
            .expect("查会话失败")
            .take(0)
            .expect("解析会话失败")
    }

    async fn attempts_of(client: &Surreal<Any>) -> Vec<AttemptRow> {
        client
            .query("SELECT mode, review_grade, correct, seq, chosen FROM attempt")
            .await
            .expect("查作答失败")
            .take(0)
            .expect("解析作答失败")
    }

    #[tokio::test]
    async fn apply_grade_upserts_single_item_and_tracks_wrong_count() {
        let client = test_client().await;
        let question = seed_question(&client, "grade1").await;

        let first = apply_grade_on(&client, &question, Grade::Good, "dev-a", false)
            .await
            .expect("首次评分");
        assert_eq!(first.state, "review");
        assert_eq!(first.repetitions, 1);
        assert_eq!(first.lapses, 0);
        assert_eq!(first.due_in_secs, 86_400);

        let row = review_row(&client, &question).await;
        assert_eq!(row.state, "review");
        assert_eq!(cents(row.ease), 250);
        assert_eq!(cents(row.interval_days), 100);
        assert_eq!(row.repetitions, 1);
        assert_eq!(row.wrong_count, 0);
        assert_eq!(row.last_result.as_deref(), Some("good"));
        assert_eq!(row.device_id.as_deref(), Some("dev-a"));
        let due: DateTime<Utc> = row.due_at.into();
        assert!(due > Utc::now(), "首次 good 应排到 1 天后");

        let second = apply_grade_on(&client, &question, Grade::Again, "dev-a", true)
            .await
            .expect("再次评分");
        assert_eq!(second.state, "learning");
        assert_eq!(second.repetitions, 0);
        assert_eq!(second.lapses, 1);
        assert_eq!(second.due_in_secs, 600);

        let row = review_row(&client, &question).await;
        assert_eq!(row.state, "learning");
        assert_eq!(cents(row.ease), 230);
        assert_eq!(row.repetitions, 0);
        assert_eq!(row.lapses, 1);
        assert_eq!(row.wrong_count, 1);
        assert_eq!(row.last_result.as_deref(), Some("again"));
        assert_eq!(review_item_count(&client).await, 1, "UPSERT 不应产生第二条");

        // bump_wrong=false 不再加错题计数，但 lapses 照常累加
        apply_grade_on(&client, &question, Grade::Again, "dev-a", false)
            .await
            .expect("第三次评分");
        let row = review_row(&client, &question).await;
        assert_eq!(row.wrong_count, 1);
        assert_eq!(row.lapses, 2);
    }

    #[tokio::test]
    async fn practice_answers_auto_grade_again_or_good() {
        let client = test_client().await;
        let wrong = seed_question(&client, "practice_wrong").await;
        let right = seed_question(&client, "practice_right").await;

        on_practice_answer_on(&client, &wrong, false, "dev-p")
            .await
            .expect("练习答错");
        let row = review_row(&client, &wrong).await;
        assert_eq!(row.state, "learning");
        assert_eq!(cents(row.ease), 230);
        assert_eq!(row.repetitions, 0);
        assert_eq!(row.lapses, 1);
        assert_eq!(row.wrong_count, 1);
        assert_eq!(row.last_result.as_deref(), Some("again"));

        on_practice_answer_on(&client, &right, true, "dev-p")
            .await
            .expect("练习答对");
        let row = review_row(&client, &right).await;
        assert_eq!(row.state, "review");
        assert_eq!(cents(row.ease), 250);
        assert_eq!(row.repetitions, 1);
        assert_eq!(row.lapses, 0);
        assert_eq!(row.wrong_count, 0);
        assert_eq!(row.last_result.as_deref(), Some("good"));
        assert_eq!(cents(row.interval_days), 100);
    }

    #[tokio::test]
    async fn review_good_after_lapse_returns_to_one_day() {
        // 线上缺陷回归：练习答错（10 分钟）→ 到期后复习答对取默认 good，
        // 应直接回到 1 天，而不是 10 分钟 × ease ≈ 23 分钟。
        let client = test_client().await;
        let question = seed_question(&client, "lapse1").await;

        on_practice_answer_on(&client, &question, false, "dev-lapse")
            .await
            .expect("练习答错");
        let row = review_row(&client, &question).await;
        assert_eq!(row.state, "learning");
        assert_eq!((row.interval_days * 86_400.0).round() as i64, 600);

        push_due_into_past(&client, &question, 1).await;
        let next = apply_grade_on(&client, &question, Grade::Good, "dev-lapse", false)
            .await
            .expect("复习答对");
        assert_eq!(cents(next.interval_days), 100);
        assert_eq!(next.due_in_secs, 86_400);
        assert_eq!(next.state, "review");
        assert_eq!(cents(next.ease), 230);
        assert_eq!(next.lapses, 1);

        let row = review_row(&client, &question).await;
        assert_eq!(cents(row.interval_days), 100);
        assert_eq!(row.state, "review");
        assert_eq!(row.last_result.as_deref(), Some("good"));
        let due: DateTime<Utc> = row.due_at.into();
        let hours = (due - Utc::now()).num_seconds() as f64 / 3600.0;
        assert!(
            (hours - 24.0).abs() < 1.0,
            "到期时间应落在 1 天后，实际 {hours} 小时"
        );
    }

    #[tokio::test]
    async fn due_queue_filters_states_and_orders_by_due_at() {
        let client = test_client().await;
        let q1 = seed_question(&client, "due1").await;
        let q2 = seed_question(&client, "due2").await;
        let q3 = seed_question(&client, "due3").await;
        for question in [&q1, &q2, &q3] {
            apply_grade_on(&client, question, Grade::Good, "dev-due", false)
                .await
                .expect("建调度项");
        }
        assert_eq!(
            due_count_on(&client).await.expect("到期计数"),
            0,
            "都排到 1 天后"
        );

        push_due_into_past(&client, &q1, 1).await;
        push_due_into_past(&client, &q2, 5).await;
        assert_eq!(due_count_on(&client).await.expect("到期计数"), 2);

        let items = due_items_on(&client, 10).await.expect("到期队列");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].question, q2, "更早到期排前面");
        assert_eq!(items[1].question, q1);
        assert_eq!(items[0].wrong_count, 0);
        assert_eq!(items[0].repetitions, 1);

        let limited = due_items_on(&client, 1).await.expect("到期队列");
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].question, q2);

        // suspended 即使已到期也不进队列
        client
            .query("UPDATE review_item SET state = 'suspended' WHERE question = $question")
            .bind(("question", q2.clone()))
            .await
            .expect("挂起失败")
            .check()
            .expect("挂起语句无错误");
        assert_eq!(due_count_on(&client).await.expect("到期计数"), 1);
        let items = due_items_on(&client, 10).await.expect("到期队列");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].question, q1);
    }

    /// 流程用到的会话 / 作答 / cursor SQL 单独在 v2 SCHEMAFULL 内存库上跑一遍：
    /// 流程测试本身跑在临时嵌入库的 SCHEMALESS 表上（为了快），schema 契约靠这条兜住。
    #[tokio::test]
    async fn review_session_sql_matches_v2_schema() {
        let client = test_client().await;
        let question = seed_question(&client, "schema_flow").await;

        let session = create_review_session_on(&client, "dev-sql", std::slice::from_ref(&question))
            .await
            .expect("建会话");
        create_attempt_on(
            &client,
            &session,
            &question,
            0,
            &["A".to_string()],
            true,
            12,
            "dev-sql",
            "good",
        )
        .await
        .expect("写作答");
        advance_cursor_on(&client, &session, 1)
            .await
            .expect("推进 cursor");
        close_session_on(&client, &session, "finished", 1, 1, 12)
            .await
            .expect("收尾");

        let sessions = sessions_of(&client).await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].mode, "review");
        assert_eq!(sessions[0].status, "finished");
        assert_eq!(sessions[0].cursor, 1);
        assert_eq!(sessions[0].answered_count, 1);
        assert_eq!(sessions[0].correct_count, 1);
        assert_eq!(sessions[0].elapsed_ms, 12);
        assert_eq!(sessions[0].questions, vec![question.clone()]);

        let attempts = attempts_of(&client).await;
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].mode, "review");
        assert_eq!(attempts[0].review_grade.as_deref(), Some("good"));
        assert_eq!(attempts[0].seq, Some(0));
        assert_eq!(attempts[0].chosen, vec!["A".to_string()]);
        assert!(attempts[0].correct);
    }

    #[tokio::test]
    async fn review_flow_answers_schedules_and_finishes_session() {
        let (db, dir) = test_db("flow-answers").await;
        let client = db.client();
        let question = seed_question(client, "flow1").await;
        apply_grade_on(client, &question, Grade::Good, "dev-flow", false)
            .await
            .expect("建调度项");
        push_due_into_past(client, &question, 1).await;

        let mut input = Cursor::new("a\n\n");
        let mut out = Vec::new();
        let args = vec!["5".to_string()];
        flow_on(&db, "dev-flow", &args, &mut input, &mut out)
            .await
            .expect("复习流程");
        let text = String::from_utf8(out).expect("输出为 UTF-8");

        assert!(text.contains("到期复习 1 题（共 1 题到期）"), "{text}");
        assert!(text.contains("到期 1 小时前 · ease 2.5 · 连对 1"), "{text}");
        assert!(
            text.contains("反馈 [a]gain / [h]ard / [g]ood / [e]asy（回车默认 good）"),
            "{text}"
        );
        assert!(text.contains("下次复习：2.5 天（"), "{text}");
        assert!(
            text.contains("复习完成：1 题 / 对 1 / 错 0 / 正确率 100.0%"),
            "{text}"
        );

        let row = review_row(client, &question).await;
        assert_eq!(row.state, "review");
        assert_eq!(cents(row.interval_days), 250);
        assert_eq!(row.repetitions, 2);
        assert_eq!(row.wrong_count, 0);

        let sessions = sessions_of(client).await;
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.mode, "review");
        assert_eq!(session.status, "finished");
        assert_eq!(session.title.as_deref(), Some("复习 · 1 题"));
        assert_eq!(session.order_mode, "sequential");
        assert!(!session.weighted);
        assert_eq!(session.question_count, 1);
        assert_eq!(session.answered_count, 1);
        assert_eq!(session.correct_count, 1);
        assert_eq!(session.cursor, 1, "答完一题 cursor 推进到 1");
        assert!(session.elapsed_ms >= 0, "耗时已回填");
        assert_eq!(session.questions, vec![question.clone()]);

        let attempts = attempts_of(client).await;
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].mode, "review");
        assert_eq!(attempts[0].review_grade.as_deref(), Some("good"));
        assert!(attempts[0].correct);
        assert_eq!(attempts[0].seq, Some(0));
        assert_eq!(attempts[0].chosen, vec!["A".to_string()]);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn review_flow_with_empty_queue_prints_hint_and_skips_session() {
        let (db, dir) = test_db("flow-empty").await;
        let client = db.client();
        let mut input = Cursor::new("");
        let mut out = Vec::new();
        flow_on(&db, "dev-empty", &[], &mut input, &mut out)
            .await
            .expect("复习流程");
        let text = String::from_utf8(out).expect("输出为 UTF-8");
        assert!(
            text.contains("没有到期的复习题。答错过的题会在这里按 SM-2 间隔重新出现。"),
            "{text}"
        );
        assert!(sessions_of(client).await.is_empty(), "空队列不建会话");

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn review_flow_quit_marks_session_abandoned() {
        let (db, dir) = test_db("flow-quit").await;
        let client = db.client();
        let question = seed_question(client, "flow2").await;
        apply_grade_on(client, &question, Grade::Good, "dev-quit", false)
            .await
            .expect("建调度项");
        push_due_into_past(client, &question, 3).await;

        let mut input = Cursor::new("q\n");
        let mut out = Vec::new();
        flow_on(&db, "dev-quit", &[], &mut input, &mut out)
            .await
            .expect("复习流程");
        let text = String::from_utf8(out).expect("输出为 UTF-8");
        assert!(
            text.contains("已退出复习（本次会话标记 abandoned）"),
            "{text}"
        );

        let sessions = sessions_of(client).await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].status, "abandoned");
        assert_eq!(sessions[0].answered_count, 0);
        assert!(attempts_of(client).await.is_empty());

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn review_flow_skip_writes_nothing_and_finishes() {
        let (db, dir) = test_db("flow-skip").await;
        let client = db.client();
        let question = seed_question(client, "flow3").await;
        apply_grade_on(client, &question, Grade::Good, "dev-skip", false)
            .await
            .expect("建调度项");
        push_due_into_past(client, &question, 0).await;

        let mut input = Cursor::new("s\n");
        let mut out = Vec::new();
        flow_on(&db, "dev-skip", &[], &mut input, &mut out)
            .await
            .expect("复习流程");
        let text = String::from_utf8(out).expect("输出为 UTF-8");
        assert!(text.contains("已到期 · ease 2.5"), "{text}");
        assert!(text.contains("复习完成：0 题 / 对 0 / 错 0"), "{text}");
        assert!(attempts_of(client).await.is_empty(), "跳过不写 attempt");

        let sessions = sessions_of(client).await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].status, "finished");
        assert_eq!(sessions[0].cursor, 1, "跳过也推进到下一题");

        // 跳过不等于遗忘：调度状态原样保留
        let row = review_row(client, &question).await;
        assert_eq!(row.repetitions, 1);
        assert_eq!(row.last_result.as_deref(), Some("good"));

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn review_flow_meta_favorite_then_answer() {
        let (db, dir) = test_db("meta-fav").await;
        let client = db.client();
        let question = seed_question(client, "meta_fav").await;
        apply_grade_on(client, &question, Grade::Good, "dev-meta", false)
            .await
            .expect("建调度项");
        push_due_into_past(client, &question, 1).await;

        // f 被消费后重问同一题，随后才真正作答
        let mut input = Cursor::new("f\na\n\n");
        let mut out = Vec::new();
        flow_on(&db, "dev-meta", &[], &mut input, &mut out)
            .await
            .expect("复习流程");
        let text = String::from_utf8(out).expect("输出为 UTF-8");

        assert!(text.contains("已收藏本题（再输 f 取消）"), "{text}");
        let saved = note_row(client, &question).await.expect("应写入收藏记录");
        assert!(saved.favorite, "f 应打开收藏位");
        assert_eq!(saved.content, "");
        assert_eq!(attempts_of(client).await.len(), 1, "f 不能被当成作答");

        let sessions = sessions_of(client).await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].answered_count, 1);
        assert_eq!(sessions[0].cursor, 1, "f 不推进 cursor，只有作答推进一次");

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn review_flow_meta_note_then_answer() {
        let (db, dir) = test_db("meta-note").await;
        let client = db.client();
        let question = seed_question(client, "meta_note").await;
        apply_grade_on(client, &question, Grade::Good, "dev-meta", false)
            .await
            .expect("建调度项");
        push_due_into_past(client, &question, 1).await;

        let mut input = Cursor::new("n 这题记一下\na\n\n");
        let mut out = Vec::new();
        flow_on(&db, "dev-meta", &[], &mut input, &mut out)
            .await
            .expect("复习流程");
        let text = String::from_utf8(out).expect("输出为 UTF-8");

        assert!(text.contains("笔记已保存（5 字）"), "{text}");
        let saved = note_row(client, &question).await.expect("应写入笔记记录");
        assert_eq!(saved.content, "这题记一下");
        assert!(!saved.favorite, "写笔记不该动收藏位");
        assert_eq!(attempts_of(client).await.len(), 1, "n 不能被当成作答");

        let sessions = sessions_of(client).await;
        assert_eq!(sessions[0].answered_count, 1);
        assert_eq!(sessions[0].cursor, 1, "写笔记不推进 cursor");

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn review_flow_invalid_answer_still_retries() {
        let (db, dir) = test_db("meta-invalid").await;
        let client = db.client();
        let question = seed_question(client, "meta_invalid").await;
        apply_grade_on(client, &question, Grade::Good, "dev-meta", false)
            .await
            .expect("建调度项");
        push_due_into_past(client, &question, 1).await;

        // z9 不是元命令：仍走原来的"无法识别，重试"，不能被 note 吞掉
        let mut input = Cursor::new("z9\na\n\n");
        let mut out = Vec::new();
        flow_on(&db, "dev-meta", &[], &mut input, &mut out)
            .await
            .expect("复习流程");
        let text = String::from_utf8(out).expect("输出为 UTF-8");

        assert!(text.contains("无法识别: z9，重试"), "{text}");
        assert!(
            note_row(client, &question).await.is_none(),
            "z9 不该写 note"
        );
        assert_eq!(attempts_of(client).await.len(), 1, "非法输入不写 attempt");

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
