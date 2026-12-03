//! 线上库薄层：连接、抽题、写 attempt/session/review_item、统计。遵循 migrations/shuati/0002 的 v2 schema。

pub mod schema;
pub mod session;
pub mod question;

pub use schema::{
    connect, now, rid_key, signup, tomorrow, Db, ModuleCount, RecordParams, ReviewEntry, TodayStat,
};
pub use session::{close_stale_sessions, StaleReport};
pub use question::QuestionFilter;

#[cfg(test)]
mod tests {
    use super::*;
    use shuati_core::model::Question;
    use surrealdb::engine::any::Any;
    use surrealdb::types::{Datetime, RecordId};
    use surrealdb::Surreal;

    const MIGRATION_V2: &str = include_str!("../../../migrations/shuati/0002_m2_m3_m4.surql");

    async fn mem_db() -> Db {
        let client = surrealdb::engine::any::connect("mem://")
            .await
            .expect("内存库可用");
        client
            .use_ns("shuati")
            .use_db("db_test")
            .await
            .expect("命名空间可用");
        shuati_core::db::migrate(&client)
            .await
            .expect("v1 基线失败");
        client
            .query(MIGRATION_V2)
            .await
            .expect("v2 失败")
            .check()
            .expect("v2 无错误");
        Db { inner: client as Surreal<Any> }
    }

    /// 建一个会话；`age_min` 决定 `updated_at` 有多旧
    async fn seed_session(
        db: &Db,
        key: &str,
        mode: &str,
        status: &str,
        device: Option<&str>,
        age_min: i64,
    ) -> RecordId {
        let created = Datetime::from(chrono::Utc::now() - chrono::Duration::try_days(2).unwrap());
        let updated = Datetime::from(
            chrono::Utc::now() - chrono::Duration::try_minutes(age_min).unwrap(),
        );
        db.client()
            .query(
                "CREATE type::record('practice_session', $key) CONTENT { \
                    mode: $mode, status: $status, title: $title, module: NONE, paper: NONE, \
                    order_mode: 'random', weighted: false, question_count: 0, questions: [], \
                    cursor: 0, answered_count: 0, correct_count: 0, \
                    started_at: $created, finished_at: NONE, elapsed_ms: 0, \
                    device_id: $device, created_at: $created, updated_at: $updated }",
            )
            .bind(("key", key.to_string()))
            .bind(("mode", mode.to_string()))
            .bind(("status", status.to_string()))
            .bind(("title", format!("{mode} 会话")))
            .bind(("created", created))
            .bind(("device", device.map(|d| d.to_string())))
            .bind(("updated", updated))
            .await
            .expect("建会话失败")
            .check()
            .expect("建会话无错误");
        RecordId::new("practice_session", key.to_string())
    }

    async fn seed_attempt(db: &Db, session: &RecordId, key: &str, correct: bool, ms: i64) {
        db.client()
            .query(
                "CREATE type::record('attempt', $key) CONTENT { \
                    question: question:q1, session: $s, mode: 'practice', seq: 0, chosen: ['A'], \
                    correct: $ok, elapsed_ms: $ms, answered_at: time::now(), \
                    device_id: 'me', created_at: time::now(), updated_at: time::now() }",
            )
            .bind(("key", key.to_string()))
            .bind(("s", session.clone()))
            .bind(("ok", correct))
            .bind(("ms", ms))
            .await
            .expect("建作答失败")
            .check()
            .expect("建作答无错误");
    }

    #[derive(Debug, serde::Deserialize, surrealdb::types::SurrealValue)]
    struct SessionRow {
        status: String,
        answered_count: i64,
        correct_count: i64,
        elapsed_ms: i64,
        finished_at: Option<Datetime>,
    }

    async fn session_row(db: &Db, id: &RecordId) -> SessionRow {
        let rows: Vec<SessionRow> = db
            .client()
            .query(
                "SELECT status, answered_count, correct_count, elapsed_ms, finished_at \
                 FROM $s",
            )
            .bind(("s", id.clone()))
            .await
            .expect("读会话")
            .take(0)
            .expect("解析会话");
        rows.into_iter().next().expect("会话存在")
    }

    #[tokio::test]
    async fn stale_sessions_are_closed_with_recounted_totals() {
        let db = mem_db().await;
        let stale = seed_session(&db, "s_stale", "practice", "active", Some("me"), 60).await;
        seed_attempt(&db, &stale, "a1", true, 1200).await;
        seed_attempt(&db, &stale, "a2", false, 800).await;

        // 三种不该被碰的：可续刷的 paper、别的设备、刚创建还在跑
        let paper = seed_session(&db, "s_paper", "paper", "active", Some("me"), 60).await;
        let other = seed_session(&db, "s_other", "review", "active", Some("other"), 60).await;
        let fresh = seed_session(&db, "s_fresh", "random", "active", Some("me"), 0).await;

        let report = close_stale_sessions(&db, "me", 30).await.expect("收尾");
        assert_eq!(report.closed, 1, "{report:?}");
        assert_eq!(report.detail.len(), 1);
        assert!(report.detail[0].contains("practice"), "{report:?}");

        let closed = session_row(&db, &stale).await;
        assert_eq!(closed.status, "abandoned");
        assert_eq!(closed.answered_count, 2, "按 attempt 现算，不信任旧计数");
        assert_eq!(closed.correct_count, 1);
        assert_eq!(closed.elapsed_ms, 2000);
        assert!(closed.finished_at.is_some(), "必须写 finished_at");

        for (id, why) in [
            (&paper, "paper 靠 cursor 续刷，不能收"),
            (&other, "别的设备的会话不能动"),
            (&fresh, "闲置不够久，可能正在另一个终端跑"),
        ] {
            let row = session_row(&db, id).await;
            assert_eq!(row.status, "active", "{why}");
        }
    }

// ---------------- 抽题过滤（三种 filter 的 SQL 都要在 4.0.1 上真跑） ----------------

    async fn seed_q(db: &Db, key: &str, module: &str, weight: i64) -> RecordId {
        db.client()
            .query(
                "CREATE type::record('question', $key) CONTENT { \
                    module: $m, qtype: 'single', stem: '<p>题干</p>', \
                    options: [{ key: 'A', text: '甲' }], answer: ['A'], sources: [], \
                    weight: $w, tags: [], images: [], hash: $key, dup_candidates: [] }",
            )
            .bind(("key", key.to_string()))
            .bind(("m", module.to_string()))
            .bind(("w", weight))
            .await
            .expect("建题失败")
            .check()
            .expect("建题无错误");
        RecordId::new("question", key.to_string())
    }

    async fn mark_attempted(db: &Db, question: &RecordId, key: &str) {
        db.client()
            .query(
                "CREATE type::record('attempt', $key) CONTENT { \
                    question: $q, session: NONE, mode: 'practice', seq: 0, chosen: ['A'], \
                    correct: false, elapsed_ms: 1, answered_at: time::now(), \
                    device_id: 'me', created_at: time::now(), updated_at: time::now() }",
            )
            .bind(("key", key.to_string()))
            .bind(("q", question.clone()))
            .await
            .expect("写作答失败")
            .check()
            .expect("写作答无错误");
    }

    async fn mark_wrong_item(db: &Db, question: &RecordId) {
        db.client()
            .query(
                "CREATE review_item CONTENT { \
                    question: $q, state: 'learning', ease: 2.3, interval_days: 0.007, \
                    repetitions: 0, lapses: 1, due_at: time::now(), \
                    last_reviewed_at: time::now(), last_result: 'again', wrong_count: 2, \
                    device_id: 'me', created_at: time::now(), updated_at: time::now() }",
            )
            .bind(("q", question.clone()))
            .await
            .expect("建复习项失败")
            .check()
            .expect("建复习项无错误");
    }

    fn keys(rows: &[Question]) -> Vec<String> {
        let mut v: Vec<String> = rows
            .iter()
            .map(|q| rid_key(q.id.as_ref().expect("有 id")))
            .collect();
        v.sort();
        v
    }

    #[tokio::test]
    async fn pick_questions_honours_each_filter() {
        let db = mem_db().await;
        let fresh = seed_q(&db, "f1", "常识判断", 1).await;
        let done = seed_q(&db, "d1", "常识判断", 5).await;
        seed_q(&db, "other", "数量关系", 9).await;
        mark_attempted(&db, &done, "att1").await;
        mark_wrong_item(&db, &done).await;

        // All：先新后旧（两道都该在，且不越模块）
        let all = db
            .pick_questions(Some("常识判断"), 10, QuestionFilter::All, || 0.5)
            .await
            .expect("All");
        assert_eq!(keys(&all), vec!["question:d1", "question:f1"]);

        // New：只留没做过的
        let new = db
            .pick_questions(Some("常识判断"), 10, QuestionFilter::New, || 0.5)
            .await
            .expect("New");
        assert_eq!(keys(&new), vec!["question:f1"]);

        // Wrong：只留错题本里的
        let wrong = db
            .pick_questions(Some("常识判断"), 10, QuestionFilter::Wrong, || 0.5)
            .await
            .expect("Wrong");
        assert_eq!(keys(&wrong), vec!["question:d1"]);

        // 跨模块（module=None）时不做模块限制
        let wide = db
            .pick_questions(None, 10, QuestionFilter::All, || 0.5)
            .await
            .expect("跨模块");
        assert_eq!(wide.len(), 3);
        let _ = fresh;
    }

    #[tokio::test]
    async fn pick_questions_returns_empty_without_crash() {
        let db = mem_db().await;
        for filter in [
            QuestionFilter::All,
            QuestionFilter::New,
            QuestionFilter::Wrong,
        ] {
            let got = db
                .pick_questions(None, 5, filter, || 0.5)
                .await
                .expect("空库可查");
            assert!(got.is_empty(), "{filter:?} 空库应为空");
        }
    }

    #[tokio::test]
    async fn clean_database_reports_nothing() {
        let db = mem_db().await;
        let report = close_stale_sessions(&db, "me", 30).await.expect("收尾");
        assert!(report.is_empty(), "{report:?}");
    }
}
