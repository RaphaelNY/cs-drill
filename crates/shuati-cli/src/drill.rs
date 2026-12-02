//! 通用答题循环：练习、检索开练（`drill`）、复盘重练（`papers review`）共用一套行为。
//!
//! 之前这段逻辑在 `main.rs` 里，只有练习能用；复盘要"重练某一题"时就得复制一遍。
//! 搬到这里之后，**一处改动三处生效**——`f` 收藏、`n` 笔记、`s` 跳过、`q` 退出、
//! EOF/Ctrl-C 收尾、判分进 SM-2，全都只有一份实现。
//!
//! 会话由本模块自己建（`practice_session`），调用方只负责"练哪些题、叫什么名字"。

use crate::db::{self, Db};
use crate::domain::{self, AnswerInput, Session, SessionEvent};
use crate::note;
use crate::review;
use crate::ui;
use anyhow::Result;
use std::io::{BufRead, Write};
use std::time::Instant;
use shuati_core::model::Question;

/// 跑一场问答：建会话 → 逐题作答 → 收尾（正常结束 `finished`，中途退出/中断 `abandoned`）。
///
/// - `title`：会话标题（`练习 · 常识判断` / `重练 · 某卷 #3`）
/// - `module`：写进 `practice_session.module`，跨模块/复盘重练传 `None`
/// - `mode`：`practice` / `review` 等，写进 `practice_session.mode` 与 `attempt.mode`
#[allow(clippy::too_many_arguments)] // 会话/题目/输入输出各一份，拆结构体只会多一层解包
pub async fn run_questions(
    db: &Db,
    device_id: &str,
    title: &str,
    module: Option<&str>,
    mode: &str,
    questions: &[Question],
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<()> {
    if questions.is_empty() {
        writeln!(out, "没有可练的题。")?;
        return Ok(());
    }
    let session_id = db
        .create_session(title, module, mode, questions, device_id)
        .await?;

    let ids: Vec<String> = questions
        .iter()
        .map(|q| q.id.as_ref().map(db::rid_key).unwrap_or_default())
        .collect();
    let mut session = Session::new(ids);
    let total = questions.len();
    let session_start = Instant::now();

    while let Some(idx) = session.current() {
        let Some(q) = questions.get(idx) else {
            session.advance(None);
            continue;
        };
        let qid = match q.id.clone() {
            Some(id) => id,
            None => {
                session.advance(None);
                continue;
            }
        };
        ui::show_question(out, idx + 1, total, q, "")?;
        write!(out, "你的答案> ")?;
        out.flush()?;

        let mut line = String::new();
        let start = Instant::now();
        if input.read_line(&mut line)? == 0 {
            // EOF = Ctrl-D / 管道结束 / Ctrl-C 中断：会话必须收尾，不能留在 active
            session.quit();
            db.finish_session(&session_id, "abandoned", session.answered, session.correct)
                .await?;
            writeln!(
                out,
                "\n{}",
                ui::paint(
                    ui::Tone::Warn,
                    &format!(
                        "练习中断 · 会话已标记 abandoned（答 {} / 对 {}）",
                        session.answered, session.correct
                    )
                )
            )?;
            return Ok(());
        }
        // f 收藏 / n 文本 记笔记：这一行被消费，重问同一题（不推进、不写作答）
        if note::handle_answer_meta(db, device_id, &qid, &line, out).await? {
            continue;
        }
        match domain::parse_answer_input(&line) {
            AnswerInput::Quit => {
                db.finish_session(&session_id, "abandoned", session.answered, session.correct)
                    .await?;
                writeln!(out, "已退出练习（会话标记为 abandoned）")?;
                return Ok(());
            }
            AnswerInput::Skip => {
                if matches!(session.advance(None), SessionEvent::Finished { .. }) {
                    break;
                }
                continue;
            }
            AnswerInput::Invalid(msg) => {
                writeln!(out, "{msg}，重试（s 跳过 / q 退出）")?;
                continue;
            }
            AnswerInput::Choices(keys) => {
                let elapsed = start.elapsed().as_millis() as u64;
                let ok = domain::grade(q, &keys);
                db.record_attempt(&session_id, &qid, idx, &keys, ok, elapsed, device_id)
                    .await?;
                // 判分结果直接喂给 SM-2：对 → good，错 → again（错题本计数 +1）
                review::on_practice_answer(db, &qid, ok, device_id).await?;
                ui::show_verdict(out, q, &keys, ok)?;
                if let SessionEvent::Finished { answered, correct } = session.advance(Some(ok)) {
                    db.finish_session(&session_id, "finished", answered, correct)
                        .await?;
                    ui::summary_card(
                        out,
                        "练习完成",
                        total as i64,
                        answered as i64,
                        correct as i64,
                        session_start.elapsed().as_millis() as u64,
                    )?;
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use surrealdb::engine::any::Any;
    use surrealdb::types::SurrealValue;
    use surrealdb::Surreal;

    const MIGRATION_V2: &str = include_str!("../../../migrations/shuati/0002_m2_m3_m4.surql");
    /// 多用户：owner 字段 + record access（内存引擎也要能应用）
    const MIGRATION_V4: &str = include_str!("../../../migrations/shuati/0004_auth.surql");

    async fn mem_db() -> Db {
        let client = surrealdb::engine::any::connect("mem://")
            .await
            .expect("内存库可用");
        client
            .use_ns("shuati")
            .use_db("drill_test")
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
        client
            .query(MIGRATION_V4)
            .await
            .expect("v4 失败")
            .check()
            .expect("v4 无错误");
        Db::from_client(client as Surreal<Any>)
    }

    async fn seed(db: &Db, key: &str, answer: &str) -> Question {
        let created: Option<Question> = db
            .client()
            .query(
                "CREATE type::record('question', $key) CONTENT { \
                    module: '常识判断', qtype: 'single', stem: '<p>题干</p>', \
                    options: [{ key: 'A', text: '甲' }, { key: 'B', text: '乙' }], \
                    answer: [$a], sources: [], weight: 1, tags: [], images: [], \
                    hash: $key, dup_candidates: [] }",
            )
            .bind(("key", key.to_string()))
            .bind(("a", answer.to_string()))
            .await
            .expect("建题失败")
            .take(0)
            .expect("解析建题");
        created.expect("题目存在")
    }

    #[derive(Debug, surrealdb::types::SurrealValue)]
    struct SessionRow {
        status: String,
        mode: String,
        question_count: i64,
        answered_count: i64,
        correct_count: i64,
    }

    async fn session_of(db: &Db) -> SessionRow {
        let rows: Vec<SessionRow> = db
            .client()
            .query(
                "SELECT status, mode, question_count, answered_count, correct_count \
                 FROM practice_session ORDER BY started_at DESC LIMIT 1",
            )
            .await
            .expect("读会话")
            .take(0)
            .expect("解析会话");
        rows.into_iter().next().expect("有会话")
    }

    #[tokio::test]
    async fn answers_all_and_finishes_with_summary() {
        let db = mem_db().await;
        let q1 = seed(&db, "d1", "A").await;
        let q2 = seed(&db, "d2", "A").await;
        let mut input = std::io::Cursor::new(b"a\nb\n".to_vec());
        let mut out = Vec::new();
        run_questions(
            &db,
            "dev",
            "练习 · 测试",
            None,
            "practice",
            &[q1, q2],
            &mut input,
            &mut out,
        )
        .await
        .expect("跑完");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("练习完成"), "{text}");
        let row = session_of(&db).await;
        assert_eq!(row.status, "finished");
        assert_eq!(row.mode, "practice");
        assert_eq!(row.question_count, 2);
        assert_eq!(row.answered_count, 2);
        assert_eq!(row.correct_count, 1, "第一题对、第二题错");
    }

    #[tokio::test]
    async fn single_question_redrill_creates_its_own_session() {
        let db = mem_db().await;
        let q = seed(&db, "d3", "A").await;
        let mut input = std::io::Cursor::new(b"a\n".to_vec());
        let mut out = Vec::new();
        run_questions(
            &db,
            "dev",
            "重练 · 某卷 #3",
            Some("常识判断"),
            "practice",
            std::slice::from_ref(&q),
            &mut input,
            &mut out,
        )
        .await
        .expect("跑完");
        let row = session_of(&db).await;
        assert_eq!(row.question_count, 1);
        assert_eq!(row.answered_count, 1);
        assert_eq!(row.correct_count, 1);
    }

    #[tokio::test]
    async fn quit_and_eof_mark_abandoned() {
        let db = mem_db().await;
        let q = seed(&db, "d4", "A").await;

        // q 退出
        let mut input = std::io::Cursor::new(b"q\n".to_vec());
        let mut out = Vec::new();
        run_questions(
            &db,
            "dev",
            "练习 · 退出",
            None,
            "practice",
            std::slice::from_ref(&q),
            &mut input,
            &mut out,
        )
        .await
        .expect("跑完");
        assert_eq!(session_of(&db).await.status, "abandoned");

        // EOF（等价 Ctrl-C）
        let mut input = std::io::Cursor::new(Vec::new());
        let mut out = Vec::new();
        run_questions(
            &db,
            "dev",
            "练习 · 中断",
            None,
            "practice",
            std::slice::from_ref(&q),
            &mut input,
            &mut out,
        )
        .await
        .expect("跑完");
        assert_eq!(session_of(&db).await.status, "abandoned");
        assert!(
            String::from_utf8(out).unwrap().contains("练习中断"),
            "EOF 要打印中断提示"
        );
    }

    #[tokio::test]
    async fn empty_question_list_is_a_no_op() {
        let db = mem_db().await;
        let mut input = std::io::Cursor::new(Vec::new());
        let mut out = Vec::new();
        run_questions(&db, "dev", "空", None, "practice", &[], &mut input, &mut out)
            .await
            .expect("空列表");
        assert!(String::from_utf8(out).unwrap().contains("没有可练的题"));
        let rows: Vec<SessionRow> = db
            .client()
            .query("SELECT status, mode, question_count, answered_count, correct_count FROM practice_session")
            .await
            .expect("读会话")
            .take(0)
            .expect("解析");
        assert!(rows.is_empty(), "空列表不该建会话");
    }
}
