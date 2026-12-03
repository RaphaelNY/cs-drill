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

pub mod queue;
pub mod sm2;
pub mod tui_api;

pub use self::queue::{due_count, due_items, DueItem};
pub use self::sm2::{
    apply_grade, auto_grade, format_interval, initial_state, on_practice_answer, parse_grade,
    schedule, Grade, ReviewState,
};
pub use self::tui_api::{close, queue, start_session, submit, NextReview};

use self::queue::{due_count_on, due_items_on, question_on};
use self::sm2::{apply_grade_on, trim_float};
use self::tui_api::{
    advance_cursor_on, close_session_on, create_attempt_on, create_review_session_on,
};

use crate::db::{self, Db};
use crate::domain::{self, AnswerInput};
use crate::ui;
use anyhow::Result;
use chrono::{DateTime, Duration, Local, Utc};
use std::io::{BufRead, Write};
use std::time::Instant;
use surrealdb::engine::any::Any;
use surrealdb::types::RecordId;
use surrealdb::Surreal;

/// `review` 默认复习多少题
const DEFAULT_QUEUE_LIMIT: usize = 20;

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
    use super::queue::*;
    use super::sm2::*;
    use super::tui_api::*;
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
