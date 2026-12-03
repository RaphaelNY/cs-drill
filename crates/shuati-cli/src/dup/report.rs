//! 重复题合并计划的渲染层：终端明细表、引用改写清单、风险提示，以及落盘的 JSON 计划。

use std::io::Write;

use serde::Serialize;

use crate::ui;

use super::detect::{Candidate, ConflictEntry, TableHits};

#[derive(Debug, Serialize)]
pub(super) struct PlanSummary {
    pub(super) groups: usize,
    pub(super) records: usize,
    pub(super) reducible: usize,
}

/// `dups json <path>` 落盘的完整计划（**不是**数据库写入）。
#[derive(Debug, Serialize)]
pub(super) struct PlanFile {
    pub(super) generated_at: String,
    pub(super) dry_run: bool,
    pub(super) group_rule: &'static str,
    pub(super) keeper_rule: &'static str,
    pub(super) summary: PlanSummary,
    pub(super) groups: Vec<Candidate>,
    pub(super) references: Vec<TableHits>,
    pub(super) conflicts: Vec<ConflictEntry>,
}

pub(super) const GROUP_RULE: &str =
    "dup_candidates 连成的连通分量：A→B、B→C 并为同一组；单条记录不成组，自环与未知 id 忽略";
pub(super) const KEEPER_RULE: &str = "sources 条数多者优先 → weight 高者 → id 字典序最小";

const RISK_BULLETS: [&str; 3] = [
    "review_item.question / note.question 是 UNIQUE：同组 keep 与 drop 都有行时直接改写会撞索引，必须先合并状态再删多余项。",
    "数组快照必须去重：卷/会话里同时含 keep 与 drop 时，替换后会出现两个相同 id。",
    "去重会缩短 questions 数组：active 会话的 cursor 必须按被删位置回退，否则续刷会跳题或重题。",
];

/// 打印出来的「改写动作」只是说明书，本文件不执行任何写语句。
fn action_for(table: &str) -> &'static str {
    match table {
        "attempt" => "逐行改写：attempt SET question = $keep WHERE question = $dropped",
        "review_item" => {
            "逐行改写且先合并状态：review_item SET question = $keep WHERE question = $dropped（UNIQUE）"
        }
        "note" => "逐行改写且先合并正文：note SET question = $keep WHERE question = $dropped（UNIQUE）",
        "practice_session" => {
            "数组快照：questions 内 drop → keep 后去重，active 会话按删位回退 cursor"
        }
        "exam_paper" => "数组快照：questions 内 drop → keep 后去重，并核对 question_count",
        _ => "",
    }
}

pub(super) fn print_groups(
    out: &mut impl Write,
    groups: &[Candidate],
    limit: usize,
) -> std::io::Result<()> {
    let shown = groups.len().min(limit);
    let keep_width = groups
        .iter()
        .take(shown)
        .map(|c| ui::display_width(&c.keep))
        .max()
        .unwrap_or(0)
        .max(ui::display_width("保留者"));
    if shown < groups.len() {
        crate::ui::section(
            out,
            &format!("明细（前 {shown} 组 / 共 {} 组）", groups.len()),
        )?;
    } else {
        crate::ui::section(out, &format!("明细（全部 {} 组）", groups.len()))?;
    }
    writeln!(
        out,
        "  {}  {}  {}  {}  {}  被合并者",
        ui::pad_display_right("序号", 4),
        ui::pad_display("保留者", keep_width),
        ui::pad_display_right("源数", 4),
        ui::pad_display_right("权重", 4),
        ui::pad_display_right("tags", 4)
    )?;
    for (i, cand) in groups.iter().take(shown).enumerate() {
        writeln!(
            out,
            "  {}  {}  {}  {}  {}  {}",
            ui::pad_display_right(&(i + 1).to_string(), 4),
            ui::pad_display(&cand.keep, keep_width),
            ui::pad_display_right(&cand.merged_sources.len().to_string(), 4),
            ui::pad_display_right(&cand.merged_weight.to_string(), 4),
            ui::pad_display_right(&cand.merged_tags.len().to_string(), 4),
            short_drops(&cand.drop)
        )?;
    }
    Ok(())
}

pub(super) fn print_references(out: &mut impl Write, hits: &[TableHits]) -> std::io::Result<()> {
    let name_width = hits
        .iter()
        .map(|h| ui::display_width(h.table))
        .max()
        .unwrap_or(0)
        .max(ui::display_width("practice_session"));
    crate::ui::section(out, "引用改写清单（只读统计，未执行）")?;
    for hit in hits {
        writeln!(
            out,
            "  {}  {} 行  {}",
            ui::pad_display(hit.table, name_width),
            ui::pad_display_right(&hit.rows.to_string(), 4),
            action_for(hit.table)
        )?;
    }
    let total: i64 = hits.iter().map(|h| h.rows).sum();
    writeln!(
        out,
        "  {} {}",
        crate::ui::paint(
            if total > 0 {
                crate::ui::Tone::Warn
            } else {
                crate::ui::Tone::Dim
            },
            &format!("合计 {total} 行")
        ),
        crate::ui::paint(
            crate::ui::Tone::Dim,
            &format!("引用需改写（跨 {} 张表；数组快照一行一改）", hits.len())
        )
    )?;
    Ok(())
}

/// 被合并者列表：最多显示 2 条，其余折成 `…+N`（否则 10 条一组会把表格撑成面条）
fn short_drops(drops: &[String]) -> String {
    const MAX_SHOWN: usize = 2;
    if drops.len() <= MAX_SHOWN {
        return drops.join(", ");
    }
    format!(
        "{}, …+{}",
        drops[..MAX_SHOWN].join(", "),
        drops.len() - MAX_SHOWN
    )
}

pub(super) fn print_conflicts(
    out: &mut impl Write,
    conflicts: &[ConflictEntry],
) -> std::io::Result<()> {
    crate::ui::section(out, "风险提示")?;
    for bullet in RISK_BULLETS {
        writeln!(
            out,
            "  {} {bullet}",
            crate::ui::paint(crate::ui::Tone::Warn, "·")
        )?;
    }
    if conflicts.is_empty() {
        writeln!(
            out,
            "\n唯一索引潜在冲突组：0 组（review_item / note 都还没有同组 keep+drop 共存）"
        )?;
        return Ok(());
    }
    writeln!(out, "\n唯一索引潜在冲突组：{} 组", conflicts.len())?;
    for entry in conflicts {
        if !entry.review_item.is_empty() {
            writeln!(
                out,
                "  · review_item：保留者 {} 已被引用，且 {} 也有行 → 先合并复习状态再删多余项",
                entry.keep,
                entry.review_item.join(", ")
            )?;
        }
        if !entry.note.is_empty() {
            writeln!(
                out,
                "  · note：保留者 {} 已被引用，且 {} 也有行 → 先合并正文再删多余项",
                entry.keep,
                entry.note.join(", ")
            )?;
        }
    }
    Ok(())
}

pub(super) fn human_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_drops_folds_long_lists() {
        let two = vec!["a".to_string(), "b".to_string()];
        assert_eq!(short_drops(&two), "a, b");
        let five: Vec<String> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            short_drops(&five),
            "a, b, …+3",
            "超过两条要折叠，避免表格被撑散"
        );
        assert_eq!(short_drops(&[]), "");
    }
}
