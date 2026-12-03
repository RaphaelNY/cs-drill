//! 交卷报告：attempt 汇总、逐模块统计、用时对比，以及错题复盘的取数与渲染。
//!
//! `finish_and_report` 是交卷的唯一写入口（置 `finished` + 打报告），行内 `run_session`
//! 走完最后一道题时调用它；`print_wrong_review` 同时给交卷报告（前 6 条）和
//! `papers review`（全量）用。

use std::collections::BTreeMap;
use std::io::Write;

use anyhow::Result;
use shuati_core::model::Question;
use surrealdb::types::{RecordId, SurrealValue};

use super::{fmt_clock, pace_note, PaperSession};
use crate::db::{rid_key, Db};
use crate::ui;

/// `SELECT question, correct FROM attempt WHERE session = $s`
#[derive(Debug, Clone, SurrealValue)]
pub(super) struct AttemptRow {
    pub(super) question: RecordId,
    pub(super) correct: bool,
}

/// `SELECT id, module FROM question WHERE id IN $ids`
#[derive(Debug, Clone, SurrealValue)]
struct ModuleRow {
    id: RecordId,
    module: String,
}

/// 逐模块统计。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct ModuleStat {
    pub(super) total: i64,
    pub(super) answered: i64,
    pub(super) correct: i64,
}

/// 复盘用的错题行（attempt + 题目）
pub(super) struct WrongEntry {
    /// 完整题目（单题/整卷重练都直接交给 drill）
    pub(super) full: Question,
    pub(super) seq: Option<i64>,
    pub(super) module: String,
    pub(super) stem: String,
    pub(super) chosen: String,
    pub(super) answer: String,
}

#[derive(Debug, SurrealValue)]
struct WrongAttemptRow {
    question: RecordId,
    chosen: Vec<String>,
    seq: Option<i64>,
}

#[derive(Debug, SurrealValue)]
struct AnswerRow {
    id: RecordId,
    module: String,
    stem: String,
    options: Vec<ShOption>,
    answer: Vec<String>,
}

#[derive(Debug, Clone, SurrealValue)]
struct ShOption {
    key: String,
    text: String,
}

/// 取某场会话的错题（按卷内题序）
pub(super) async fn fetch_wrong_entries(db: &Db, session: &RecordId) -> Result<Vec<WrongEntry>> {
    let rows: Vec<WrongAttemptRow> = db
        .client()
        .query(
            "SELECT question, chosen, seq FROM attempt \
             WHERE session = $s AND correct = false ORDER BY seq",
        )
        .bind(("s", session.clone()))
        .await?
        .take(0)?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<RecordId> = rows.iter().map(|r| r.question.clone()).collect();
    let questions: Vec<AnswerRow> = db
        .client()
        .query("SELECT id, module, stem, options, answer FROM question WHERE id IN $ids")
        .bind(("ids", ids))
        .await?
        .take(0)?;
    let by_id: std::collections::HashMap<String, &AnswerRow> = questions
        .iter()
        .map(|q| (crate::db::rid_key(&q.id), q))
        .collect();
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(q) = by_id.get(&crate::db::rid_key(&row.question)) else {
            continue;
        };
        let as_question = Question {
            id: Some(q.id.clone()),
            module: q.module.clone(),
            qtype: "single".into(),
            stem: q.stem.clone(),
            options: q
                .options
                .iter()
                .map(|o| shuati_core::model::QuestionOption {
                    key: o.key.clone(),
                    text: o.text.clone(),
                })
                .collect(),
            answer: q.answer.clone(),
            explanation: None,
            sources: vec![],
            weight: 1,
            tags: vec![],
            images: vec![],
            hash: String::new(),
            dup_candidates: vec![],
            qid: None,
            material_id: None,
        };
        entries.push(WrongEntry {
            seq: row.seq,
            module: q.module.clone(),
            stem: ui::stem_preview(&as_question, 44),
            chosen: ui::format_answer(&as_question, &row.chosen),
            answer: ui::format_answer(&as_question, &q.answer),
            full: as_question,
        });
    }
    Ok(entries)
}

/// 打印错题复盘：按模块分组，`limit` 控制条数（交卷后只给前几条，完整版看 `papers review`）
pub(super) fn print_wrong_review<W: Write>(
    out: &mut W,
    title: &str,
    entries: &[WrongEntry],
    limit: usize,
) -> Result<usize> {
    if entries.is_empty() {
        return Ok(0);
    }
    let mut order: Vec<String> = Vec::new();
    for e in entries {
        if !order.contains(&e.module) {
            order.push(e.module.clone());
        }
    }
    writeln!(out)?;
    ui::rule(
        out,
        &format!("错题复盘 · {title}"),
        &format!("{} 题", entries.len()),
    )?;
    let mut shown = 0;
    for module in &order {
        if shown >= limit {
            break; // 到条数上限就不再打印空分组标题
        }
        let group: Vec<&WrongEntry> = entries.iter().filter(|e| &e.module == module).collect();
        writeln!(
            out,
            "  {} {}",
            ui::paint(ui::Tone::Title, module),
            ui::paint(ui::Tone::Bad, &format!("错 {} 题", group.len()))
        )?;
        for e in group {
            if shown >= limit {
                break;
            }
            let seq = e.seq.map(|s| format!("#{s}")).unwrap_or_else(|| "-".into());
            writeln!(
                out,
                "    {} {} 你选 {} → 正确 {}",
                ui::paint(ui::Tone::Dim, &seq),
                ui::paint(ui::Tone::Bad, "✗"),
                e.chosen,
                ui::paint(ui::Tone::Ok, &e.answer)
            )?;
            writeln!(out, "       {}", ui::paint(ui::Tone::Dim, &e.stem))?;
            shown += 1;
        }
    }
    if entries.len() > limit {
        writeln!(
            out,
            "  {}",
            ui::paint(
                ui::Tone::Dim,
                &format!("…… 还有 {} 题，papers review 看完整复盘", entries.len() - limit)
            )
        )?;
    }
    Ok(entries.len())
}

/// 交卷：置 `finished` + 逐模块报告 + 用时对比。
pub(super) async fn finish_and_report<W: Write>(db: &Db, session: &PaperSession, out: &mut W) -> Result<()> {
    let attempts = fetch_attempts(db, &session.id).await?;
    let (answered, correct, per_question) = tally(&attempts);
    let modules = fetch_modules(db, &session.questions).await?;
    let report = module_report(&session.questions, &modules, &per_question);

    db.client()
        .query(
            "UPDATE $s SET status = 'finished', cursor = $cur, answered_count = $a, \
             correct_count = $c, elapsed_ms = $ms, finished_at = time::now(), \
             updated_at = time::now()",
        )
        .bind(("s", session.id.clone()))
        .bind(("cur", session.questions.len() as i64))
        .bind(("a", answered))
        .bind(("c", correct))
        .bind(("ms", session.elapsed_ms))
        .await?
        .check()?;

    let total = session.questions.len() as i64;
    writeln!(out)?;
    ui::rule(
        out,
        &format!("交卷报告 · {}", session.title),
        &format!("{total} 题"),
    )?;
    // 表格按显示宽度对齐（汉字占两列，`{:<10}` 只数字符会把中文列拉歪）
    writeln!(
        out,
        "  {} | {} | {} | {} | {}",
        ui::pad_display("模块", 14),
        ui::pad_display_right("题量", 4),
        ui::pad_display_right("已答", 4),
        ui::pad_display_right("对", 4),
        ui::pad_display_right("正确率", 6)
    )?;
    for (module, stat) in &report {
        let ratio = if stat.answered > 0 {
            stat.correct as f64 / stat.answered as f64
        } else {
            0.0
        };
        writeln!(
            out,
            "  {} | {:>4} | {:>4} | {:>4} | {:>5.1}% {}",
            ui::pad_display(module, 14),
            stat.total,
            stat.answered,
            stat.correct,
            ui::pct(stat.correct, stat.answered),
            ui::paint(
                if stat.answered > 0 { ui::bar_tone(ratio) } else { ui::Tone::Dim },
                &ui::bar(ratio, 12)
            )
        )?;
    }
    let total_ratio = if answered > 0 {
        correct as f64 / answered as f64
    } else {
        0.0
    };
    writeln!(
        out,
        "  {} | {total:>4} | {answered:>4} | {correct:>4} | {:>5.1}% {}",
        ui::pad_display("总计", 14),
        ui::pct(correct, answered),
        ui::paint(
            if answered > 0 { ui::bar_tone(total_ratio) } else { ui::Tone::Dim },
            &ui::bar(total_ratio, 12)
        )
    )?;
    writeln!(
        out,
        "用时 {}（建议 {} 分钟）· {}",
        fmt_clock(session.elapsed_ms / 1000),
        session.duration,
        pace_note(session.duration, session.elapsed_ms)
    )?;
    // 最弱模块给一句可以直接照抄的下一步（答过的样本 <2 题不评价，避免噪声）
    // 交卷后给一份错题复盘（只给前 6 条，完整的用 papers review）。
    // 放在薄弱模块建议之前，让"错在哪"先于"下一步练什么"。
    let wrong_entries = fetch_wrong_entries(db, &session.id).await?;
    let wrong = print_wrong_review(out, &session.title, &wrong_entries, 6)?;
    if wrong > 0 {
        writeln!(
            out,
            "  {}",
            ui::paint(
                ui::Tone::Dim,
                "完整复盘：papers review <序号>（序号与 papers 列表一致）"
            )
        )?;
    }

    if let Some((module, stat)) = report
        .iter()
        .filter(|(_, stat)| stat.answered >= 2)
        .min_by_key(|(_, stat)| (stat.correct * 1000) / stat.answered.max(1))
    {
        let rate = ui::pct(stat.correct, stat.answered);
        if rate < 60.0 {
            writeln!(
                out,
                "\n{} {} 最弱（{:.1}%）→ 建议：{}",
                ui::paint(ui::Tone::Warn, "薄弱模块"),
                module,
                rate,
                ui::paint(
                    ui::Tone::Accent,
                    &format!("practice {} 20 --wrong", module)
                )
            )?;
        }
    }
    Ok(())
}

pub(super) async fn fetch_attempts(db: &Db, session: &RecordId) -> Result<Vec<AttemptRow>> {
    Ok(db
        .client()
        .query(
            "SELECT question, correct FROM attempt WHERE session = $s \
             ORDER BY answered_at, updated_at",
        )
        .bind(("s", session.clone()))
        .await?
        .take(0)?)
}

async fn fetch_modules(db: &Db, questions: &[RecordId]) -> Result<BTreeMap<String, String>> {
    if questions.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows: Vec<ModuleRow> = db
        .client()
        .query("SELECT id, module FROM question WHERE id IN $ids")
        .bind(("ids", questions.to_vec()))
        .await?
        .take(0)?;
    Ok(rows
        .into_iter()
        .map(|row| (rid_key(&row.id), row.module))
        .collect())
}

/// 同一题多次作答时后写胜出（查询已按 `answered_at` 排序，后来的覆盖先前的）。
pub(super) fn tally(attempts: &[AttemptRow]) -> (i64, i64, BTreeMap<String, bool>) {
    let mut per_question: BTreeMap<String, bool> = BTreeMap::new();
    for attempt in attempts {
        per_question.insert(rid_key(&attempt.question), attempt.correct);
    }
    let answered = per_question.len() as i64;
    let correct = per_question.values().filter(|ok| **ok).count() as i64;
    (answered, correct, per_question)
}

/// 逐模块聚合：题量按卷的题目队列算（含未作答），已答 / 对按作答记录算；
/// 模块顺序取卷内首次出现顺序。快照里已删除的题（查不到 module）直接略过。
pub(super) fn module_report(
    questions: &[RecordId],
    modules: &BTreeMap<String, String>,
    per_question: &BTreeMap<String, bool>,
) -> Vec<(String, ModuleStat)> {
    let mut order: Vec<String> = Vec::new();
    let mut stats: BTreeMap<String, ModuleStat> = BTreeMap::new();
    for question in questions {
        let key = rid_key(question);
        let Some(module) = modules.get(&key) else {
            continue;
        };
        if !stats.contains_key(module) {
            order.push(module.clone());
        }
        let stat = stats.entry(module.clone()).or_default();
        stat.total += 1;
        if let Some(correct) = per_question.get(&key) {
            stat.answered += 1;
            if *correct {
                stat.correct += 1;
            }
        }
    }
    order
        .into_iter()
        .map(|module| {
            let stat = stats.get(&module).cloned().unwrap_or_default();
            (module, stat)
        })
        .collect()
}
