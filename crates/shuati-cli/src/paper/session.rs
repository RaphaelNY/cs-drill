//! 套卷作答：开卷 / 续卷 / 逐题作答 / 断点保存，以及交卷后的错题重练（`papers review`）。
//!
//! 会话状态有 `PaperSession`（行内，定义在父模块）与 [`PaperHandle`]（TUI 薄封装）两处，
//! 后者只是前者的投影；两者共用 `persist_progress` / `create_attempt`。交卷写入与报告
//! 在 `super::report`，本模块只负责调用。

use std::io::{BufRead, Write};
use std::time::Instant;

use anyhow::{Context, Result};
use shuati_core::model::Question;
use surrealdb::types::{Datetime, RecordId, SurrealValue};

use super::list::resolve_paper_id;
use super::report::{
    fetch_attempts, fetch_wrong_entries, finish_and_report, print_wrong_review, tally, WrongEntry,
};
use super::{duration_min, fmt_clock, preview_chars, PaperSession};
use crate::db::{rid_key, Db};
use crate::domain::{self, AnswerInput};
use crate::ui;

/// `resume` 一次列出多少条可续会话。
const RESUME_LIMIT: i64 = 20;

/// 开卷用的完整行（含题目队列）。
#[derive(Debug, Clone, SurrealValue)]
struct PaperFull {
    id: RecordId,
    title: String,
    duration_min: Option<i64>,
    questions: Vec<RecordId>,
}

/// `SELECT ... FROM practice_session WHERE status = 'active'`
#[derive(Debug, Clone, SurrealValue)]
struct ActiveSessionRow {
    id: RecordId,
    mode: String,
    title: Option<String>,
    paper: Option<RecordId>,
    questions: Vec<RecordId>,
    cursor: i64,
    elapsed_ms: i64,
    question_count: i64,
    started_at: Datetime,
}

// ============================================================
// `paper <序号|关键词>`
// ============================================================

/// `paper <序号|关键词>`：按序号或关键词选卷，建 `practice_session(mode='paper')` 后逐题作答。
pub async fn start_flow(
    db: &Db,
    device_id: &str,
    args: &[String],
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let selector = args.join(" ");
    let selector = selector.trim();
    if selector.is_empty() {
        writeln!(out, "用法：paper <序号|关键词>（输入 papers 查看卷列表）")?;
        return Ok(());
    }

    let Some(paper_id) = resolve_paper_id(db, selector, out, "开卷").await? else {
        return Ok(());
    };

    let Some(paper) = load_paper(db, &paper_id).await? else {
        writeln!(out, "卷记录读取失败（可能已被重建），请重新运行 papers 查看列表。")?;
        return Ok(());
    };
    if paper.questions.is_empty() {
        writeln!(out, "卷《{}》没有题目引用，跳过。", paper.title)?;
        return Ok(());
    }

    let duration = paper
        .duration_min
        .unwrap_or_else(|| duration_min(paper.questions.len() as i64));
    let session_id = create_paper_session(db, device_id, &paper).await?;
    let mut session = PaperSession {
        id: session_id,
        paper: Some(paper.id.clone()),
        title: paper.title.clone(),
        duration,
        questions: paper.questions.clone(),
        cursor: 0,
        answered: 0,
        correct: 0,
        elapsed_ms: 0,
    };
    writeln!(
        out,
        "开始套卷：{} · {} 题 · 建议 {} 分钟（字母作答，s 跳过，q 保存退出）",
        session.title,
        session.questions.len(),
        session.duration
    )?;
    run_session(db, device_id, &mut session, input, out).await
}

// ============================================================
// TUI 入口：套卷的公开薄封装（只增不改，行内流程仍走 start_flow/run_session）
// ============================================================

/// TUI 驱动一套卷所需的最小状态。
///
/// 语义与行内一致：每题落 attempt、**只有答错才送复习调度**、`q` 保存 cursor 并保持
/// `active`、答完走 `finish_and_report` 那套交卷写入。
#[derive(Debug, Clone)]
pub struct PaperHandle {
    pub id: RecordId,
    pub paper: Option<RecordId>,
    pub title: String,
    pub duration: i64,
    pub questions: Vec<RecordId>,
    pub cursor: usize,
    pub answered: i64,
    pub correct: i64,
    pub elapsed_ms: i64,
}

impl PaperHandle {
    fn session(&self) -> PaperSession {
        PaperSession {
            id: self.id.clone(),
            paper: self.paper.clone(),
            title: self.title.clone(),
            duration: self.duration,
            questions: self.questions.clone(),
            cursor: self.cursor,
            answered: self.answered,
            correct: self.correct,
            elapsed_ms: self.elapsed_ms,
        }
    }
}

/// 开新卷：解析「序号 / 关键词」→ 建会话。解析失败返回 `None`（提示已写进内部 sink）。
pub async fn prepare(db: &Db, device_id: &str, selector: &str) -> Result<Option<PaperHandle>> {
    let mut sink = Vec::new();
    let Some(paper_id) = resolve_paper_id(db, selector, &mut sink, "开卷").await? else {
        let text = String::from_utf8_lossy(&sink).into_owned();
        return Err(anyhow::anyhow!("{}", text.trim()));
    };
    let Some(paper) = load_paper(db, &paper_id).await? else {
        return Err(anyhow::anyhow!("卷记录读取失败（可能已被重建）"));
    };
    if paper.questions.is_empty() {
        return Err(anyhow::anyhow!("卷《{}》没有题目引用", paper.title));
    }
    let duration = paper
        .duration_min
        .unwrap_or_else(|| duration_min(paper.questions.len() as i64));
    let session_id = create_paper_session(db, device_id, &paper).await?;
    Ok(Some(PaperHandle {
        id: session_id,
        paper: Some(paper.id.clone()),
        title: paper.title.clone(),
        duration,
        questions: paper.questions.clone(),
        cursor: 0,
        answered: 0,
        correct: 0,
        elapsed_ms: 0,
    }))
}

/// 续最近一条 `active` 的套卷会话（等价于行内 `resume` 的第一条）。
pub async fn resume_latest(db: &Db) -> Result<Option<PaperHandle>> {
    let rows = fetch_active_sessions(db).await?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(None);
    };
    let total = total_of(&row);
    Ok(Some(PaperHandle {
        id: row.id.clone(),
        paper: row.paper.clone(),
        title: row
            .title
            .clone()
            .unwrap_or_else(|| "（未命名套卷）".to_string()),
        duration: 0,
        questions: row.questions.clone(),
        cursor: row.cursor.clamp(0, total) as usize,
        answered: 0,
        correct: 0,
        elapsed_ms: row.elapsed_ms.max(0),
    }))
}

/// 一题落库：attempt + （答错时）复习调度 + 推进 cursor + 保存进度。
pub async fn record_answer(
    db: &Db,
    handle: &mut PaperHandle,
    index: usize,
    chosen: &[String],
    correct: bool,
    elapsed_ms: i64,
    device_id: &str,
) -> Result<()> {
    let question = handle
        .questions
        .get(index)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("题号越界：{index}"))?;
    let session = handle.session();
    create_attempt(
        db,
        device_id,
        &session,
        &question,
        index + 1,
        chosen,
        correct,
        elapsed_ms,
    )
    .await?;
    if !correct {
        // 套卷只把答错送进复习调度；答对是预期结果，不写 review_item。
        crate::review::on_practice_answer(db, &question, false, device_id).await?;
    }
    handle.answered += 1;
    if correct {
        handle.correct += 1;
    }
    handle.elapsed_ms += elapsed_ms;
    handle.cursor = (index + 1).min(handle.questions.len());
    save_progress(db, handle).await
}

/// 保存 cursor / 计数 / 累计耗时（会话保持 `active`）。
pub async fn save_progress(db: &Db, handle: &PaperHandle) -> Result<()> {
    let session = handle.session();
    persist_progress(db, &session).await
}

/// 交卷：与行内 `finish_and_report` 同一套写入（计数由 attempts 汇总）。
pub async fn finish(db: &Db, handle: &PaperHandle) -> Result<()> {
    let session = handle.session();
    let mut sink = Vec::new();
    finish_and_report(db, &session, &mut sink).await
}

// ============================================================
// 套卷复盘：交卷后按卷回看错题
// ============================================================

/// `papers review <序号|关键词>`：回看某卷最近一次交卷的错题
pub async fn review_flow(
    db: &Db,
    device_id: &str,
    args: &[String],
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let selector = args.join(" ");
    let selector = selector.trim();
    if selector.is_empty() {
        writeln!(out, "用法：papers review <序号|关键词>（先 papers 看列表）")?;
        return Ok(());
    }
    let Some(paper_id) = resolve_paper_id(db, selector, out, "看复盘").await? else {
        return Ok(());
    };
    let Some(paper) = load_paper(db, &paper_id).await? else {
        writeln!(out, "卷记录读取失败（可能已被重建），请重新运行 papers 查看列表。")?;
        return Ok(());
    };

    #[derive(Debug, SurrealValue)]
    struct SessionRow {
        id: RecordId,
        finished_at: Option<Datetime>,
        answered_count: i64,
        correct_count: i64,
        device_id: Option<String>,
    }
    let rows: Vec<SessionRow> = db
        .client()
        .query(
            "SELECT id, finished_at, answered_count, correct_count, device_id \
             FROM practice_session \
             WHERE mode = 'paper' AND status = 'finished' AND paper = $p \
             ORDER BY finished_at DESC LIMIT 1",
        )
        .bind(("p", paper.id.clone()))
        .await?
        .take(0)?;
    let Some(session) = rows.into_iter().next() else {
        writeln!(
            out,
            "卷《{}》还没有交卷记录：先 paper <序号> 做一遍，交卷后就能在这里看错题。",
            paper.title
        )?;
        return Ok(());
    };
    writeln!(
        out,
        "\n{}",
        ui::paint(
            ui::Tone::Dim,
            &format!(
                "最近一次交卷：答 {} / 对 {} · {}",
                session.answered_count,
                session.correct_count,
                session
                    .device_id
                    .map(|d| format!("设备 {d}"))
                    .unwrap_or_else(|| "未知设备".into())
            )
        )
    )?;
    let entries = fetch_wrong_entries(db, &session.id).await?;
    let wrong = print_wrong_review(out, &paper.title, &entries, usize::MAX)?;
    if wrong == 0 {
        writeln!(out, "{}", ui::paint(ui::Tone::Ok, "这卷全对，没有错题。"))?;
        return Ok(());
    }

    // 复盘之后可以直接挑一题重练：只问卷内题号，回车结束
    let seqs: Vec<String> = entries
        .iter()
        .filter_map(|e| e.seq.map(|s| s.to_string()))
        .collect();
    // 错题号只列前 8 个，避免 20 题时提示行被撑到换行
    let shown: Vec<&str> = seqs.iter().take(8).map(|s| s.as_str()).collect();
    let more = if seqs.len() > shown.len() {
        format!(" 等 {} 题", seqs.len())
    } else {
        String::new()
    };
    let hint = format!(
        "重练哪一题？（all 全部 / 单个题号 / 3,7 多选，回车结束；错题：{}{more}）> ",
        shown.join(",")
    );
    write!(out, "\n{}", ui::paint(ui::Tone::Dim, &hint))?;
    out.flush()?;
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let picked = line.trim();
    if picked.is_empty() {
        return Ok(());
    }

    // `all` = 整卷错题开一场；`3,7` = 指定几题；单个数字 = 单题
    let (title, selected): (String, Vec<Question>) = if picked.eq_ignore_ascii_case("all")
        || picked == "*"
        || picked == "全部"
    {
        let mut ordered: Vec<&WrongEntry> = entries.iter().collect();
        ordered.sort_by_key(|e| e.seq.unwrap_or(i64::MAX));
        (
            format!("重练 · {} 全部错题", paper.title),
            ordered.into_iter().map(|e| e.full.clone()).collect(),
        )
    } else {
        let mut picked_entries: Vec<&WrongEntry> = Vec::new();
        for part in picked.split([',', '，', ' ']).filter(|p| !p.is_empty()) {
            let Ok(seq) = part.parse::<i64>() else {
                writeln!(
                    out,
                    "{}",
                    ui::paint(
                        ui::Tone::Warn,
                        &format!("无法识别的题号 {part:?}（可输入 all / 单个题号 / 3,7 这样的列表）")
                    )
                )?;
                return Ok(());
            };
            match entries.iter().find(|e| e.seq == Some(seq)) {
                Some(entry) => picked_entries.push(entry),
                None => {
                    writeln!(
                        out,
                        "{}",
                        ui::paint(
                            ui::Tone::Warn,
                            &format!("这卷第 {seq} 题不在错题里（可选：{}）", seqs.join(","))
                        )
                    )?;
                    return Ok(());
                }
            }
        }
        let label = if picked_entries.len() == 1 {
            format!("重练 · {} #{}", paper.title, picked_entries[0].seq.unwrap_or(0))
        } else {
            format!("重练 · {}", paper.title)
        };
        (
            label,
            picked_entries.into_iter().map(|e| e.full.clone()).collect(),
        )
    };

    if selected.is_empty() {
        return Ok(());
    }
    let module = if selected.iter().all(|q| q.module == selected[0].module) {
        Some(selected[0].module.clone())
    } else {
        None
    };
    writeln!(
        out,
        "{}",
        ui::paint(
            ui::Tone::Dim,
            &format!("—— {}（{} 题）——", title, selected.len())
        )
    )?;
    crate::drill::run_questions(
        db,
        device_id,
        &title,
        module.as_deref(),
        "practice",
        &selected,
        input,
        out,
    )
    .await?;
    let _ = session.finished_at;
    Ok(())
}

async fn load_paper(db: &Db, id: &RecordId) -> Result<Option<PaperFull>> {
    Ok(db.client().select(id.clone()).await?)
}

/// 建套卷会话：`mode='paper'`、顺序作答、题队列快照 + `cursor=0`。
async fn create_paper_session(db: &Db, device_id: &str, paper: &PaperFull) -> Result<RecordId> {
    let created: Option<RecordId> = db
        .client()
        .query(
            "CREATE practice_session CONTENT {
                mode: 'paper', status: 'active', title: $title, paper: $paper,
                module: NONE, order_mode: 'sequential', weighted: false,
                question_count: $n, questions: $qs, cursor: 0,
                answered_count: 0, correct_count: 0, started_at: time::now(),
                elapsed_ms: 0, device_id: $d, owner: $auth.id, created_at: time::now(),
                updated_at: time::now()
             }",
        )
        .bind(("title", paper.title.clone()))
        .bind(("paper", paper.id.clone()))
        .bind(("n", paper.questions.len() as i64))
        .bind(("qs", paper.questions.clone()))
        .bind(("d", device_id.to_string()))
        .await?
        .take(0)?;
    created.context("创建套卷会话失败：无 id 返回")
}

// ============================================================
// 逐题作答（起卷与续刷共用）
// ============================================================

/// 从 `session.cursor` 起逐题作答，直到交卷或退出。
async fn run_session<I: BufRead, W: Write>(
    db: &Db,
    device_id: &str,
    session: &mut PaperSession,
    input: &mut I,
    out: &mut W,
) -> Result<()> {
    let total = session.questions.len();
    while session.cursor < total {
        let index = session.cursor;
        let question_id = session.questions[index].clone();
        let Some(question) = db.question(&question_id).await? else {
            writeln!(out, "（题目 {} 加载失败，跳过）", rid_key(&question_id))?;
            session.cursor += 1;
            persist_progress(db, session).await?;
            continue;
        };

        let extra = format!(
            "已用 {} / 建议 {} 分钟",
            fmt_clock(session.elapsed_ms / 1000),
            session.duration
        );
        ui::show_question(out, index + 1, total, &question, &extra)?;
        write!(out, "你的答案（字母，s 跳过，q 保存退出）> ")?;
        out.flush()?;

        let started = Instant::now();
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            // EOF 等价于 q：保存进度，会话保持 active。
            persist_progress(db, session).await?;
            saved_notice(out, session.cursor, total)?;
            return Ok(());
        }
        let per_question_ms = started.elapsed().as_millis() as i64;

        match domain::parse_answer_input(&line) {
            AnswerInput::Quit => {
                persist_progress(db, session).await?;
                saved_notice(out, session.cursor, total)?;
                return Ok(());
            }
            AnswerInput::Skip => {
                session.elapsed_ms += per_question_ms;
                session.cursor += 1;
                persist_progress(db, session).await?;
            }
            AnswerInput::Invalid(msg) => {
                writeln!(out, "{msg}，重试（s 跳过 / q 保存退出）")?;
            }
            AnswerInput::Choices(keys) => {
                let correct = domain::grade(&question, &keys);
                create_attempt(
                    db,
                    device_id,
                    session,
                    &question_id,
                    index + 1,
                    &keys,
                    correct,
                    per_question_ms,
                )
                .await?;
                ui::show_verdict(out, &question, &keys, correct)?;
                if !correct {
                    // 套卷只把答错送进复习调度；答对是预期结果，不写 review_item。
                    crate::review::on_practice_answer(db, &question_id, false, device_id).await?;
                }
                session.answered += 1;
                if correct {
                    session.correct += 1;
                }
                session.elapsed_ms += per_question_ms;
                session.cursor += 1;
                persist_progress(db, session).await?;
            }
        }
    }
    finish_and_report(db, session, out).await
}

fn saved_notice(out: &mut impl Write, cursor: usize, total: usize) -> std::io::Result<()> {
    writeln!(
        out,
        "已保存进度（第 {cursor}/{total} 题），输入 resume 继续；要放弃用 resume <序号> drop"
    )
}

/// 每题落一次：`cursor` 是断点续刷的唯一依据，计数与累计耗时一起写回。
async fn persist_progress(db: &Db, session: &PaperSession) -> Result<()> {
    db.client()
        .query(
            "UPDATE $s SET cursor = $cur, answered_count = $a, correct_count = $c, \
             elapsed_ms = $ms, updated_at = time::now()",
        )
        .bind(("s", session.id.clone()))
        .bind(("cur", session.cursor as i64))
        .bind(("a", session.answered))
        .bind(("c", session.correct))
        .bind(("ms", session.elapsed_ms))
        .await?
        .check()?;
    Ok(())
}

/// 套卷的一题作答：`mode='paper'` + `paper` 冗余 + 卷内 1 起题号。
#[allow(clippy::too_many_arguments)]
async fn create_attempt(
    db: &Db,
    device_id: &str,
    session: &PaperSession,
    question: &RecordId,
    seq: usize,
    chosen: &[String],
    correct: bool,
    elapsed_ms: i64,
) -> Result<()> {
    db.client()
        .query(
            "CREATE attempt CONTENT {
                question: $q, session: $s, paper: $p, mode: 'paper', seq: $seq,
                chosen: $c, correct: $ok, elapsed_ms: $ms, review_grade: NONE,
                answered_at: time::now(), device_id: $d, owner: $auth.id,
                created_at: time::now(), updated_at: time::now()
             }",
        )
        .bind(("q", question.clone()))
        .bind(("s", session.id.clone()))
        .bind(("p", session.paper.clone()))
        .bind(("seq", seq as i64))
        .bind(("c", chosen.to_vec()))
        .bind(("ok", correct))
        .bind(("ms", elapsed_ms))
        .bind(("d", device_id.to_string()))
        .await?
        .check()?;
    Ok(())
}

// ============================================================
// `resume [序号|drop]`
// ============================================================

/// `resume`：列出可续的套卷会话，`resume <序号>` 从 `cursor` 接着答，`resume <序号> drop` 放弃。
pub async fn resume_flow(
    db: &Db,
    device_id: &str,
    args: &[String],
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let all = fetch_active_sessions(db).await?;
    let (papers, others): (Vec<ActiveSessionRow>, Vec<ActiveSessionRow>) = all
        .into_iter()
        .partition(|row| row.mode == "paper");

    let Some(selector) = args.first().map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        if papers.is_empty() {
            writeln!(out, "没有可续的会话。")?;
        } else {
            writeln!(out, "可续的套卷会话（{} 个）：", papers.len())?;
            for (i, row) in papers.iter().enumerate() {
                writeln!(out, "{}", session_line(i + 1, row))?;
            }
            writeln!(out, "提示：resume <序号> 继续，resume <序号> drop 放弃")?;
        }
        if !others.is_empty() {
            writeln!(
                out,
                "（另有 {} 个未完成的练习 / 复习会话，不支持续刷）",
                others.len()
            )?;
        }
        return Ok(());
    };

    let index = match selector.parse::<usize>() {
        Ok(n) if n >= 1 => n,
        _ => {
            writeln!(out, "用法：resume [序号|drop]（先输入 resume 查看可续会话）")?;
            return Ok(());
        }
    };
    let Some(row) = papers.get(index - 1).cloned() else {
        writeln!(out, "没有第 {index} 个可续会话（输入 resume 查看列表）")?;
        return Ok(());
    };
    let title = row
        .title
        .clone()
        .unwrap_or_else(|| "（未命名套卷）".to_string());
    let total = row.questions.len();

    if args
        .iter()
        .skip(1)
        .any(|arg| arg.eq_ignore_ascii_case("drop"))
    {
        db.client()
            .query(
                "UPDATE $s SET status = 'abandoned', finished_at = time::now(), \
                 updated_at = time::now()",
            )
            .bind(("s", row.id.clone()))
            .await?
            .check()?;
        writeln!(
            out,
            "已放弃会话：{title}（停在第 {}/{} 题）",
            row.cursor.max(0),
            total
        )?;
        return Ok(());
    }

    let attempts = fetch_attempts(db, &row.id).await?;
    let (answered, correct, _) = tally(&attempts);
    let stored_duration = match row.paper.clone() {
        Some(paper) => load_paper(db, &paper).await?.and_then(|full| full.duration_min),
        None => None,
    };
    let duration = stored_duration.unwrap_or_else(|| duration_min(total as i64));
    let mut session = PaperSession {
        id: row.id.clone(),
        paper: row.paper.clone(),
        title: title.clone(),
        duration,
        questions: row.questions.clone(),
        cursor: (row.cursor.max(0) as usize).min(total),
        answered,
        correct,
        elapsed_ms: row.elapsed_ms.max(0),
    };
    writeln!(
        out,
        "继续套卷：{title} · 从第 {} 题开始（共 {} 题，已答 {}，已用 {}）",
        session.cursor + 1,
        total,
        answered,
        fmt_clock(session.elapsed_ms / 1000)
    )?;
    run_session(db, device_id, &mut session, input, out).await
}

async fn fetch_active_sessions(db: &Db) -> Result<Vec<ActiveSessionRow>> {
    Ok(db
        .client()
        .query(
            "SELECT id, mode, title, paper, questions, cursor, elapsed_ms, question_count, \
             started_at FROM practice_session WHERE status = 'active' \
             ORDER BY started_at DESC LIMIT $limit",
        )
        .bind(("limit", RESUME_LIMIT))
        .await?
        .take(0)?)
}

/// `  1. 卷名（126 题）· 进度 37/126 · 已用 12:34 · 开始于 2026-12-01 22:03`
fn session_line(index: usize, row: &ActiveSessionRow) -> String {
    let total = total_of(row);
    let title = row
        .title
        .clone()
        .unwrap_or_else(|| "（未命名套卷）".to_string());
    format!(
        "  {index}. {}（{total} 题）· 进度 {}/{} · 已用 {} · 开始于 {}",
        preview_chars(&title, 30),
        row.cursor.clamp(0, total),
        total,
        fmt_clock(row.elapsed_ms.max(0) / 1000),
        row.started_at
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M")
    )
}

/// 题目总数以快照长度为准，`question_count` 只是冗余。
fn total_of(row: &ActiveSessionRow) -> i64 {
    let snapshot = row.questions.len() as i64;
    if snapshot > 0 {
        snapshot
    } else {
        row.question_count
    }
}
