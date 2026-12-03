//! 练习会话：创建 / 写作答 / 收尾，以及启动时清理上次进程遗留的 active 会话。

use super::schema::Db;
use anyhow::{Context, Result};
use shuati_core::model::Question;
use surrealdb::types::{Datetime, RecordId};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StaleReport {
    /// 被收尾的会话数
    pub closed: usize,
    /// 每个会话的一句摘要（`review · 复习 · 3 题`），给启动提示用
    pub detail: Vec<String>,
}

impl StaleReport {
    pub fn is_empty(&self) -> bool {
        self.closed == 0
    }
}

/// 一次作答聚合（按会话重算计数用）
#[derive(Debug, surrealdb::types::SurrealValue)]
struct SessionTally {
    answered: i64,
    correct: i64,
    ms: Option<i64>,
}

/// 启动时收尾：把上次进程遗留的 `active` 会话关掉。
///
/// # 为什么需要
/// Ctrl-C / 断电 / `kill -9` 时进程来不及回写，会话会永远停在 `status='active'`：
/// 计数是 0、`finished_at` 是空，`stats` 和 `sync` 的体检都会把它们当成"进行中"。
/// 进程内能优雅收尾的路径（`q` / EOF / Ctrl-C 第一次）已经各自回写了，这里只兜底硬中断。
///
/// # 边界
/// - 只碰**本设备**（`device_id = $d`）的会话：别的设备可能正在另一台机器上真跑着。
/// - 不碰 `paper`：套卷靠 `cursor` 落库就能续刷，收掉它等于毁掉进度。
/// - 只碰闲置超过 `stale_minutes` 的：避免误伤同时在跑的第二个终端。
/// - 计数按 `attempt` 表现算（不信任会话上的旧值），状态记 `abandoned`。
pub async fn close_stale_sessions(
    db: &Db,
    device_id: &str,
    stale_minutes: i64,
) -> Result<StaleReport> {
    #[derive(Debug, surrealdb::types::SurrealValue)]
    struct Row {
        id: RecordId,
        mode: String,
        title: Option<String>,
    }

    let cutoff = Datetime::from(
        chrono::Utc::now()
            - chrono::Duration::try_minutes(stale_minutes.max(1)).expect("分钟数合法"),
    );
    let rows: Vec<Row> = db
        .client()
        .query(
            "SELECT id, mode, title FROM practice_session \
             WHERE status = 'active' AND mode != 'paper' \
               AND device_id = $d AND updated_at < $cutoff",
        )
        .bind(("d", device_id.to_string()))
        .bind(("cutoff", cutoff))
        .await?
        .take(0)?;

    let mut report = StaleReport::default();
    for row in rows {
        let tally: Vec<SessionTally> = db
            .client()
            .query(
                "SELECT count() AS answered, count(correct = true) AS correct, \
                        math::sum(elapsed_ms) AS ms \
                 FROM attempt WHERE session = $s GROUP ALL",
            )
            .bind(("s", row.id.clone()))
            .await?
            .take(0)?;
        let tally = tally.into_iter().next().unwrap_or(SessionTally {
            answered: 0,
            correct: 0,
            ms: None,
        });
        db.client()
            .query(
                "UPDATE $s SET status = 'abandoned', answered_count = $a, \
                    correct_count = $c, elapsed_ms = $ms, finished_at = time::now(), \
                    updated_at = time::now()",
            )
            .bind(("s", row.id.clone()))
            .bind(("a", tally.answered))
            .bind(("c", tally.correct))
            .bind(("ms", tally.ms.unwrap_or(0)))
            .await?
            .check()?;
        report.closed += 1;
        report.detail.push(format!(
            "{} · {} · {} 题",
            row.mode,
            row.title.unwrap_or_else(|| "未命名".into()),
            tally.answered
        ));
    }
    Ok(report)
}

impl Db {
    /// 创建练习会话，返回会话 id 与题目 id 列表
    pub async fn create_session(
        &self,
        title: &str,
        module: Option<&str>,
        mode: &str,
        questions: &[Question],
        device_id: &str,
    ) -> Result<RecordId> {
        let qids: Vec<RecordId> = questions.iter().filter_map(|q| q.id.clone()).collect();
        let created: Option<RecordId> = self
            .inner
            .query(
                "CREATE practice_session CONTENT {
                    mode: $mode, status: 'active', title: $title,
                    module: $m, order_mode: 'random', weighted: true,
                    question_count: $n, questions: $qs, cursor: 0,
                    answered_count: 0, correct_count: 0,
                    started_at: time::now(), elapsed_ms: 0,
                    device_id: $d, owner: $auth.id,
                    created_at: time::now(), updated_at: time::now()
                }",
            )
            .bind(("mode", mode.to_string()))
            .bind(("title", title.to_string()))
            .bind(("m", module.map(|m| m.to_string())))
            .bind(("n", questions.len() as i64))
            .bind(("qs", qids))
            .bind(("d", device_id.to_string()))
            .await?
            .take(0)?;
        created.context("创建会话失败：无 id 返回")
    }

    /// 记录一题作答
    #[allow(clippy::too_many_arguments)] // 一次作答的字段就是这么多，拆参数结构体反而绕
    pub async fn record_attempt(
        &self,
        session: &RecordId,
        question: &RecordId,
        seq: usize,
        chosen: &[String],
        correct: bool,
        elapsed_ms: u64,
        device_id: &str,
    ) -> Result<()> {
        self.inner
            .query(
                "CREATE attempt CONTENT {
                    question: $q, session: $s, mode: 'practice',
                    seq: $seq, chosen: $c, correct: $ok,
                    elapsed_ms: $ms, answered_at: time::now(),
                    device_id: $d, owner: $auth.id,
                    created_at: time::now(), updated_at: time::now()
                }",
            )
            .bind(("q", question.clone()))
            .bind(("s", session.clone()))
            .bind(("seq", seq as i64))
            .bind(("c", chosen.to_vec()))
            .bind(("ok", correct))
            .bind(("ms", elapsed_ms as i64))
            .bind(("d", device_id.to_string()))
            .await?
            .check()?;
        Ok(())
    }

    // 复习调度不再走这里：`review::on_practice_answer` 负责按 SM-2 更新 review_item。
    // 旧的 mark_wrong 已删除——它用了 4.0.1 不存在的 `type::thing` 与 `??=`，
    // 且会把 ease 重置成 2.5，语义与 M3 的四档调度冲突。

    /// 结束/放弃会话，回填计数
    pub async fn finish_session(
        &self,
        session: &RecordId,
        status: &str,
        answered: usize,
        correct: usize,
    ) -> Result<()> {
        self.inner
            .query(
                "UPDATE $s SET status = $st, answered_count = $a,
                    correct_count = $c, finished_at = time::now(),
                    updated_at = time::now()",
            )
            .bind(("s", session.clone()))
            .bind(("st", status.to_string()))
            .bind(("a", answered as i64))
            .bind(("c", correct as i64))
            .await?
            .check()?;
        Ok(())
    }
}
