//! 会话：候选池取数、建会话、逐题落库、收尾，以及 TUI 用的薄封装。
//!
//! 行内 `flow` 是无限模式的完整流程；`prepare` / `record` / `close` 只把它拆成
//! 「能由外部驱动」的三步（TUI 用），落库语义与行内完全一致。
//! 实现都拿裸连接（`&Surreal<Any>`），内存引擎可直接驱动同一段代码。

use std::io::{BufRead, Write};
use std::time::Instant;

use anyhow::{Context, Result};
use surrealdb::engine::any::Any;
use surrealdb::types::{RecordId, SurrealValue};
use surrealdb::Surreal;

use crate::db::{self, Db, QuestionFilter};
use crate::domain::{self, AnswerInput};
use crate::{note, review, ui};

use super::queue::DrawQueue;
use super::{header_line, parse_args, show_question_infinite, summary_line, thousands};

// ============================================================
// 数据库薄层：统一接 `Surreal<Any>`，测试用内存库直接驱动同一段代码
// ============================================================

#[derive(Debug, SurrealValue)]
struct CountRow {
    total: i64,
}

/// 候选池题量（空表按 0）。
///
/// 含图口径直接用 `array::len(images) = 0` 过滤，不依赖「含图」标签是否回填过——
/// 标签是给人看的，`images` 才是事实。
async fn candidate_count(
    client: &Surreal<Any>,
    include_images: bool,
    filter: QuestionFilter,
) -> Result<i64> {
    let sql = format!(
        "SELECT count() AS total FROM question {} GROUP ALL",
        where_clause(include_images, filter)
    );
    let rows: Vec<CountRow> = client.query(sql).await?.take(0)?;
    Ok(rows.first().map(|r| r.total).unwrap_or(0))
}

/// 候选池的 WHERE 片段（含 `WHERE`；条件为空时是空串）
fn where_clause(include_images: bool, filter: QuestionFilter) -> String {
    let mut conds: Vec<&str> = Vec::new();
    if !include_images {
        conds.push("array::len(images) = 0");
    }
    match filter {
        QuestionFilter::All => {}
        QuestionFilter::New => conds.push("id NOT IN (SELECT VALUE question FROM attempt)"),
        QuestionFilter::Wrong => {
            conds.push("id IN (SELECT VALUE question FROM review_item WHERE wrong_count > 0)")
        }
    }
    if conds.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conds.join(" AND "))
    }
}

/// 候选 id 全量（开局一次拿完，本机洗牌）
async fn candidate_ids(
    client: &Surreal<Any>,
    include_images: bool,
    filter: QuestionFilter,
) -> Result<Vec<RecordId>> {
    let sql = format!(
        "SELECT VALUE id FROM question {}",
        where_clause(include_images, filter)
    );
    Ok(client.query(sql).await?.take(0)?)
}

/// 开局建会话：`mode='random'`，`question_count` 写 0（无限模式没有题量快照），
/// `questions` 空数组（没有队列快照，不参与 `resume`）。
async fn open_session(client: &Surreal<Any>, device_id: &str) -> Result<RecordId> {
    let created: Option<RecordId> = client
        .query(
            "CREATE practice_session CONTENT {
                mode: 'random', status: 'active', title: $t,
                module: NONE, paper: NONE, order_mode: 'random', weighted: false,
                question_count: 0, questions: [], cursor: 0,
                answered_count: 0, correct_count: 0, started_at: time::now(),
                elapsed_ms: 0, device_id: $d, owner: $auth.id, created_at: time::now(),
                updated_at: time::now()
            }",
        )
        .bind(("t", "随机无限".to_string()))
        .bind(("d", device_id.to_string()))
        .await?
        .take(0)?;
    created.context("创建随机会话失败：无 id 返回")
}

/// 记录一题作答：`mode='random'`、`seq` 为会话内 1 起已答序号。
#[allow(clippy::too_many_arguments)] // 一次作答的字段就是这么多，拆参数结构体反而绕
async fn write_attempt(
    client: &Surreal<Any>,
    session: &RecordId,
    question: &RecordId,
    seq: i64,
    chosen: &[String],
    correct: bool,
    elapsed_ms: i64,
    device_id: &str,
) -> Result<()> {
    client
        .query(
            "CREATE attempt CONTENT {
                question: $q, session: $s, paper: NONE, mode: 'random', seq: $seq,
                chosen: $c, correct: $ok, elapsed_ms: $ms, review_grade: NONE,
                answered_at: time::now(), device_id: $d, owner: $auth.id,
                created_at: time::now(), updated_at: time::now()
            }",
        )
        .bind(("q", question.clone()))
        .bind(("s", session.clone()))
        .bind(("seq", seq))
        .bind(("c", chosen.to_vec()))
        .bind(("ok", correct))
        .bind(("ms", elapsed_ms))
        .bind(("d", device_id.to_string()))
        .await?
        .check()?;
    Ok(())
}

/// 每题答完回填会话计数（跳过不写）
async fn save_progress(
    client: &Surreal<Any>,
    session: &RecordId,
    answered: i64,
    correct: i64,
    cursor: i64,
    elapsed_ms: i64,
) -> Result<()> {
    client
        .query(
            "UPDATE $s SET answered_count = $a, correct_count = $c, cursor = $cur, \
             elapsed_ms = $ms, updated_at = time::now()",
        )
        .bind(("s", session.clone()))
        .bind(("a", answered))
        .bind(("c", correct))
        .bind(("cur", cursor))
        .bind(("ms", elapsed_ms))
        .await?
        .check()?;
    Ok(())
}

/// 收尾：`q`、EOF、本轮提示到点三条路都走这里（`finished`，不是 `abandoned`）
async fn close_session(
    client: &Surreal<Any>,
    session: &RecordId,
    answered: i64,
    correct: i64,
    cursor: i64,
    elapsed_ms: i64,
) -> Result<()> {
    client
        .query(
            "UPDATE $s SET status = 'finished', finished_at = time::now(), \
             answered_count = $a, correct_count = $c, cursor = $cur, elapsed_ms = $ms, \
             updated_at = time::now()",
        )
        .bind(("s", session.clone()))
        .bind(("a", answered))
        .bind(("c", correct))
        .bind(("cur", cursor))
        .bind(("ms", elapsed_ms))
        .await?
        .check()?;
    Ok(())
}

// ============================================================
// 流程
// ============================================================

/// `random` 主流程：洗候选 id → 建会话 → 逐题取整题 → 写完收尾。
pub async fn flow(
    db: &Db,
    device_id: &str,
    args: &[String],
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<()> {
    let opts = match parse_args(args) {
        Ok(o) => o,
        Err(msg) => {
            writeln!(out, "{msg}")?;
            return Ok(());
        }
    };

    let total = candidate_count(db.client(), opts.include_images, opts.filter).await?;
    writeln!(out)?;
    crate::ui::rule(
        out,
        &format!(
            "{}{}",
            "全随机",
            if opts.include_images {
                " · 含含图题"
            } else {
                " · 跳过含图"
            }
        ),
        &format!("{} 题可选", thousands(total)),
    )?;
    writeln!(
        out,
        "{}",
        crate::ui::paint(
            crate::ui::Tone::Dim,
            &header_line(total, opts.include_images, opts.filter)
        )
    )?;

    let ids = candidate_ids(db.client(), opts.include_images, opts.filter).await?;
    if ids.is_empty() {
        writeln!(
            out,
            "这个范围里没有可抽的题（--wrong 需要错题本非空；--new 需要还有没做过的题；含图题加 -i 才纳入）。"
        )?;
        return Ok(());
    }

    let mut queue = DrawQueue::new(ids, rand::random::<f64>);
    let session = open_session(db.client(), device_id).await?;
    let started = Instant::now();

    let mut answered: i64 = 0;
    let mut correct: i64 = 0;
    let mut answer_ms: i64 = 0;
    // 本轮提示到点时的题量（None = q / EOF 结束）
    let mut hint_hit: Option<usize> = None;

    'round: loop {
        // 本轮提示到点：以出题数计（跳过也推进，和题头的「第 N 题」对得上）
        if let Some(n) = opts.count_hint {
            if queue.served() >= n {
                hint_hit = Some(n);
                break;
            }
        }
        let Some(qid) = queue.next() else {
            break; // 候选池非空就永远有下一题（见 DrawQueue::next），这里只是收口
        };
        let Some(q) = db.question(&qid).await? else {
            // 题目被删：跳过继续，队列已前进，不影响后面
            writeln!(out, "（题目 {} 已不存在，跳过）", db::rid_key(&qid))?;
            continue;
        };

        let shown = queue.served();
        let elapsed_secs = started.elapsed().as_secs() as i64;
        show_question_infinite(out, shown, elapsed_secs, &q)?;

        // 同一题上可能要收几行：作答元命令（f 收藏 / n 笔记）和非法输入都会重问，
        // 但不推进队列、不写作答——所以重问放在内层，外层才代表「换题」。
        let start = Instant::now();
        loop {
            write!(out, "你的答案> ")?;
            out.flush()?;
            let mut line = String::new();
            if input.read_line(&mut line)? == 0 {
                // EOF ≡ q：Ctrl-C 会让 stdin 立刻 EOF，不能当异常
                break 'round;
            }
            if note::handle_answer_meta(db, device_id, &qid, &line, out).await? {
                continue;
            }
            match domain::parse_answer_input(&line) {
                AnswerInput::Choices(keys) => {
                    let per_question_ms = start.elapsed().as_millis() as i64;
                    let ok = domain::grade(&q, &keys);
                    answered += 1;
                    if ok {
                        correct += 1;
                    }
                    answer_ms += per_question_ms;
                    write_attempt(
                        db.client(),
                        &session,
                        &qid,
                        answered,
                        &keys,
                        ok,
                        per_question_ms,
                        device_id,
                    )
                    .await?;
                    ui::show_verdict(out, &q, &keys, ok)?;
                    // 判分直接喂 SM-2：对 → good，错 → again + 错题计数 +1（与练习模式同口径）
                    review::on_practice_answer(db, &qid, ok, device_id).await?;
                    save_progress(
                        db.client(),
                        &session,
                        answered,
                        correct,
                        queue.served() as i64,
                        started.elapsed().as_millis() as i64,
                    )
                    .await?;
                    break;
                }
                AnswerInput::Skip => break,
                AnswerInput::Invalid(msg) => {
                    writeln!(out, "{msg}，重试（s 跳过 / q 退出）")?;
                }
                AnswerInput::Quit => {
                    break 'round;
                }
            }
        }
    }

    let elapsed_ms = started.elapsed().as_millis() as i64;
    close_session(
        db.client(),
        &session,
        answered,
        correct,
        queue.served() as i64,
        elapsed_ms,
    )
    .await?;

    if let Some(n) = hint_hit {
        writeln!(out, "\n本轮已到 {n} 题。")?;
    } else {
        writeln!(out)?;
    }
    writeln!(
        out,
        "{}",
        summary_line(answered, correct, elapsed_ms, answer_ms)
    )?;
    Ok(())
}

// ============================================================
// TUI 入口：无限模式的公开薄封装（只增不改，行内 flow 仍走原路径）
// ============================================================

/// TUI 驱动无限模式所需的状态。
#[derive(Debug, Clone)]
pub struct RandomHandle {
    pub session: RecordId,
    pub ids: Vec<RecordId>,
    pub include_images: bool,
    pub filter: QuestionFilter,
    /// 已出题数（含跳过），对应行内的 `queue.served()`
    pub served: i64,
    pub answered: i64,
    pub correct: i64,
}

/// 取候选池 + 建会话；候选为空返回 `None`。
pub async fn prepare(
    db: &Db,
    device_id: &str,
    include_images: bool,
    filter: QuestionFilter,
) -> Result<Option<RandomHandle>> {
    let ids = candidate_ids(db.client(), include_images, filter).await?;
    if ids.is_empty() {
        return Ok(None);
    }
    let session = open_session(db.client(), device_id).await?;
    Ok(Some(RandomHandle {
        session,
        ids,
        include_images,
        filter,
        served: 0,
        answered: 0,
        correct: 0,
    }))
}

/// 一题落库：attempt + SM-2（对 good / 错 again）+ 保存进度。
#[allow(clippy::too_many_arguments)]
pub async fn record(
    db: &Db,
    handle: &RandomHandle,
    question: &RecordId,
    seq: i64,
    chosen: &[String],
    correct: bool,
    elapsed_ms: i64,
    device_id: &str,
) -> Result<()> {
    write_attempt(
        db.client(),
        &handle.session,
        question,
        seq,
        chosen,
        correct,
        elapsed_ms,
        device_id,
    )
    .await?;
    review::on_practice_answer(db, question, correct, device_id).await?;
    save_progress(
        db.client(),
        &handle.session,
        handle.answered,
        handle.correct,
        handle.served,
        elapsed_ms,
    )
    .await
}

/// 收尾：会话置 `finished`。
pub async fn close(db: &Db, handle: &RandomHandle, elapsed_ms: i64) -> Result<()> {
    close_session(
        db.client(),
        &handle.session,
        handle.answered,
        handle.correct,
        handle.served,
        elapsed_ms,
    )
    .await
}

// ============================================================
// 测试
// ============================================================

#[cfg(test)]
mod tests {
    use super::*;
    // `use super::*` 会带进来大部分名字，但 derive 宏需要的 trait 显式写更稳
    use surrealdb::engine::any::Any;
    use surrealdb::types::{RecordId, SurrealValue};
    use surrealdb::Surreal;

    const MIGRATION_V2: &str = include_str!("../../../migrations/shuati/0002_m2_m3_m4.surql");
    /// 多用户：owner 字段（写入要带 owner，测试库也得有这张表结构）
    const MIGRATION_V4: &str = include_str!("../../../migrations/shuati/0004_auth.surql");

    async fn mem_client() -> Surreal<Any> {
        let client = surrealdb::engine::any::connect("mem://")
            .await
            .expect("内存库可用");
        client
            .use_ns("shuati")
            .use_db("random_test")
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
        client
    }

    async fn seed(client: &Surreal<Any>, key: &str, images: &[&str]) -> RecordId {
        client
            .query(
                "CREATE type::record('question', $key) CONTENT { \
                    module: '常识判断', qtype: 'single', stem: '<p>题干</p>', \
                    options: [{ key: 'A', text: '甲' }], answer: ['A'], sources: [], weight: 1, \
                    tags: [], images: $images, hash: $key, dup_candidates: [] }",
            )
            .bind(("key", key.to_string()))
            .bind((
                "images",
                images.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            ))
            .await
            .expect("建题失败")
            .check()
            .expect("建题语句无错误");
        RecordId::new("question", key.to_string())
    }

    #[derive(Debug, SurrealValue)]
    struct SessionRow {
        id: RecordId,
        mode: String,
        status: String,
        title: Option<String>,
        module: Option<String>,
        order_mode: String,
        weighted: bool,
        question_count: i64,
        questions: Vec<RecordId>,
        cursor: i64,
        answered_count: i64,
        correct_count: i64,
        elapsed_ms: i64,
        device_id: Option<String>,
    }

    #[derive(Debug, SurrealValue)]
    struct AttemptRow {
        mode: String,
        session: Option<RecordId>,
        seq: Option<i64>,
        chosen: Vec<String>,
        correct: bool,
        elapsed_ms: i64,
    }

    /// 候选池过滤 + 会话/作答/收尾 SQL 在 v2 SCHEMAFULL 上跑一遍：
    /// 流程测试没法脱离 `Db`（要调 `note` / `review` 的公开 API），
    /// 所以 schema 契约靠这条单独兜住。
    #[tokio::test]
    async fn random_sql_matches_v2_schema() {
        let client = mem_client().await;
        let plain = seed(&client, "plain", &[]).await;
        seed(&client, "withimg", &["https://example.com/a.png"]).await;

        // 含图题默认排除，-i 才纳入；空表按 0
        assert_eq!(
            candidate_count(&client, false, QuestionFilter::All)
                .await
                .expect("计数"),
            1
        );
        assert_eq!(
            candidate_count(&client, true, QuestionFilter::All)
                .await
                .expect("计数"),
            2
        );
        assert_eq!(
            candidate_ids(&client, false, QuestionFilter::All)
                .await
                .expect("取 id"),
            vec![plain.clone()]
        );
        assert_eq!(
            candidate_ids(&client, true, QuestionFilter::All)
                .await
                .expect("取 id")
                .len(),
            2
        );

        // 过滤口径：--new 排除做过的；--wrong 只留在错题本里的
        assert_eq!(
            candidate_ids(&client, true, QuestionFilter::New)
                .await
                .expect("取 id")
                .len(),
            2
        );
        assert!(candidate_ids(&client, true, QuestionFilter::Wrong)
            .await
            .expect("取 id")
            .is_empty());

        let session = open_session(&client, "dev-random").await.expect("建会话");
        write_attempt(
            &client,
            &session,
            &plain,
            1,
            &["A".to_string()],
            true,
            1_500,
            "dev-random",
        )
        .await
        .expect("写作答");
        save_progress(&client, &session, 1, 1, 1, 1_500)
            .await
            .expect("回填计数");
        close_session(&client, &session, 1, 1, 1, 2_000)
            .await
            .expect("收尾");

        let sessions: Vec<SessionRow> = client
            .query(
                "SELECT id, mode, status, title, module, order_mode, weighted, \
                 question_count, questions, cursor, answered_count, correct_count, \
                 elapsed_ms, device_id FROM practice_session",
            )
            .await
            .expect("读会话失败")
            .take(0)
            .expect("解析会话失败");
        assert_eq!(sessions.len(), 1);
        let row = &sessions[0];
        assert_eq!(row.id, session);
        assert_eq!(row.mode, "random");
        assert_eq!(row.status, "finished");
        assert_eq!(row.title.as_deref(), Some("随机无限"));
        assert_eq!(row.module, None);
        assert_eq!(row.order_mode, "random");
        assert!(!row.weighted);
        assert_eq!(row.question_count, 0, "无限模式没有题量快照");
        assert!(row.questions.is_empty(), "不写队列快照");
        assert_eq!(row.cursor, 1);
        assert_eq!(row.answered_count, 1);
        assert_eq!(row.correct_count, 1);
        assert_eq!(row.elapsed_ms, 2_000);
        assert_eq!(row.device_id.as_deref(), Some("dev-random"));

        let attempts: Vec<AttemptRow> = client
            .query("SELECT mode, session, seq, chosen, correct, elapsed_ms FROM attempt")
            .await
            .expect("读作答失败")
            .take(0)
            .expect("解析作答失败");
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].mode, "random");
        assert_eq!(attempts[0].session, Some(session.clone()));
        assert_eq!(attempts[0].seq, Some(1), "seq 是 1 起已答序号");
        assert_eq!(attempts[0].chosen, vec!["A".to_string()]);
        assert!(attempts[0].correct);
        assert_eq!(attempts[0].elapsed_ms, 1_500);
    }

    #[tokio::test]
    async fn empty_table_counts_zero_instead_of_failing() {
        let client = mem_client().await;
        assert_eq!(
            candidate_count(&client, false, QuestionFilter::All)
                .await
                .expect("计数"),
            0
        );
        assert!(candidate_ids(&client, false, QuestionFilter::All)
            .await
            .expect("取 id")
            .is_empty());
    }
}
