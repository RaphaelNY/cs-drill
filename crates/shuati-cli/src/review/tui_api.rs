//! TUI 入口：复习会话的公开薄封装（只增不改，行内流程仍走 `review::flow_on`）。

use super::queue::{due_items_on, question_on};
use super::sm2::{apply_grade_on, Grade};

use crate::db::Db;
use anyhow::{Context, Result};
use surrealdb::engine::any::Any;
use surrealdb::types::RecordId;
use surrealdb::Surreal;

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

pub(super) async fn create_review_session_on(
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

pub(super) async fn close_session_on(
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
pub(super) async fn advance_cursor_on(
    client: &Surreal<Any>,
    session: &RecordId,
    cursor: usize,
) -> Result<()> {
    client
        .query("UPDATE $session_id SET cursor = $cursor, updated_at = time::now()")
        .bind(("session_id", session.clone()))
        .bind(("cursor", cursor as i64))
        .await?
        .check()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn create_attempt_on(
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
