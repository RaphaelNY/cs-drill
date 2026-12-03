//! `stats` 的取数层：库行结构 + `*_on(client: &Surreal<Any>)` 查询薄层。
//!
//! 只把行取回来，不做聚合（见 [`super::aggregate`]）、不写字节（见 [`super::render`]）。

use super::home::ResumeInfo;

use crate::db::rid_key;
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use surrealdb::engine::any::Any;
use surrealdb::types::{Datetime, RecordId, SurrealValue};
use surrealdb::Surreal;

/// 题库的含图/无图分布（终端渲染不了图，随机模式默认跳过含图题）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ImageCounts {
    pub(super) with_images: i64,
    pub(super) without_images: i64,
}

/// `SELECT question, correct, answered_at FROM attempt WHERE answered_at >= $since`
#[derive(Debug, SurrealValue)]
pub(super) struct AttemptRow {
    pub(super) question: RecordId,
    pub(super) correct: bool,
    pub(super) answered_at: Datetime,
}

/// `SELECT question, state, ease, wrong_count, due_at FROM review_item`
#[derive(Debug, SurrealValue)]
pub(super) struct ReviewRow {
    pub(super) question: RecordId,
    pub(super) state: String,
    pub(super) ease: f64,
    pub(super) wrong_count: i64,
    pub(super) due_at: Datetime,
}

/// `SELECT answered_count, correct_count FROM practice_session WHERE mode='paper' ...`
#[derive(Debug, SurrealValue)]
pub(super) struct PaperRow {
    pub(super) answered_count: i64,
    pub(super) correct_count: i64,
}

/// `SELECT id, module FROM question WHERE id IN $ids`
#[derive(Debug, SurrealValue)]
pub(super) struct ModuleRow {
    pub(super) id: RecordId,
    pub(super) module: String,
}

/// 近 [`super::FETCH_DAYS`] 天的作答（窗口统计、连续天数、月度趋势都从这一份数据里数出来）。
pub(super) async fn fetch_attempts_on(
    client: &Surreal<Any>,
    since: Datetime,
) -> Result<Vec<AttemptRow>> {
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
pub(super) async fn fetch_review_rows_on(client: &Surreal<Any>) -> Result<Vec<ReviewRow>> {
    client
        .query("SELECT question, state, ease, wrong_count, due_at FROM review_item")
        .await
        .context("读取复习条目失败")?
        .take(0)
        .context("解析复习条目失败（question / state / ease / wrong_count / due_at 结构异常）")
}

/// 已交卷的套卷会话，只取交卷时回填的两个计数。
pub(super) async fn fetch_image_counts_on(client: &Surreal<Any>) -> Result<ImageCounts> {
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

pub(super) async fn fetch_finished_papers_on(client: &Surreal<Any>) -> Result<Vec<PaperRow>> {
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
pub(super) async fn fetch_modules_on(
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

/// `SELECT title, cursor, questions, elapsed_ms FROM practice_session WHERE status='active' AND mode='paper'`
#[derive(Debug, SurrealValue)]
struct ActivePaperRow {
    title: Option<String>,
    cursor: i64,
    questions: Vec<RecordId>,
    elapsed_ms: i64,
}

/// 最近一条可续的套卷会话；没有就 `None`。
pub(super) async fn fetch_resume_on(client: &Surreal<Any>) -> Result<Option<ResumeInfo>> {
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
