//! `review` 的到期队列：未毕业、未挂起且已到期，按到期时间升序。

use crate::db::Db;
use anyhow::Result;
use shuati_core::model::Question;
use surrealdb::engine::any::Any;
use surrealdb::types::{Datetime, RecordId, SurrealValue};
use surrealdb::Surreal;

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

/// `count()` 聚合结果行。
#[derive(Debug, SurrealValue)]
pub(super) struct CountRow {
    pub(super) total: i64,
}

/// 到期队列：未毕业、未挂起且已到期，按到期时间升序。
pub async fn due_items(db: &Db, limit: usize) -> anyhow::Result<Vec<DueItem>> {
    due_items_on(db.client(), limit).await
}

/// 到期题数（stats 用），口径与 [`due_items`] 一致。
pub async fn due_count(db: &Db) -> anyhow::Result<i64> {
    due_count_on(db.client()).await
}

pub(super) async fn due_items_on(client: &Surreal<Any>, limit: usize) -> Result<Vec<DueItem>> {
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

pub(super) async fn due_count_on(client: &Surreal<Any>) -> Result<i64> {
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

pub(super) async fn question_on(
    client: &Surreal<Any>,
    question: &RecordId,
) -> Result<Option<Question>> {
    Ok(client.select(question.clone()).await?)
}
