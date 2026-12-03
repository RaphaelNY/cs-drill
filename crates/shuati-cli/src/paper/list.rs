//! 卷列表：`papers [关键词]` 的输出、关键词过滤、序号 / 关键词解析，以及表格屏取数。
//!
//! 排序口径在这里唯一确定（年份降序、卷名升序、地区兜底）：行内列表、序号选择与
//! 表格屏都从 `fetch_papers` 取同一份顺序，避免三处编号各走一边。

use std::io::Write;

use anyhow::Result;
use surrealdb::types::{RecordId, SurrealValue};

use super::{duration_min, preview_chars};
use crate::db::Db;
use crate::ui;

/// 卷列表 / 选卷用的轻量行。
#[derive(Debug, Clone, SurrealValue)]
struct PaperBrief {
    id: RecordId,
    title: String,
    year: i64,
    region: String,
    question_count: i64,
    duration_min: Option<i64>,
    modules: Vec<String>,
}

// ============================================================
// `papers [关键词]`
// ============================================================

/// `papers [关键词]`：按年份降序、卷名字典序列出套卷，支持标题 / 地区关键词过滤。
pub async fn list_flow(db: &Db, args: &[String], out: &mut impl Write) -> anyhow::Result<()> {
    let keyword = args.join(" ");
    let keyword = keyword.trim();
    let all = fetch_papers(db).await?;
    if all.is_empty() {
        writeln!(out, "没有匹配的卷。先运行 papers build 从题库生成套卷。")?;
        return Ok(());
    }
    let needle = keyword.to_lowercase();
    let matched = keyword_matches(&all, &needle);
    if matched.is_empty() {
        writeln!(out, "没有匹配的卷。先运行 papers build 从题库生成套卷。")?;
        return Ok(());
    }

    if needle.is_empty() {
        writeln!(
            out,
            "共 {} 份卷（papers <关键词> 过滤，paper <序号> 开卷）：",
            matched.len()
        )?;
    } else {
        writeln!(
            out,
            "共 {} 份卷匹配“{keyword}”（序号是全表序号，可直接 paper <序号> 开卷）：",
            matched.len()
        )?;
    }
    for (ordinal, paper) in &matched {
        writeln!(
            out,
            "  {} {}",
            ui::paint(ui::Tone::Accent, &format!("{:>3}.", ordinal + 1)),
            paper_line(paper)
        )?;
    }
    Ok(())
}

/// 关键词过滤，返回 `(全表 0 起序号, 卷)`。
///
/// 序号必须是全表序号而不是过滤结果的序号，否则 `papers 国考` 里看到的"1"和
/// `paper 1` 实际开的那份卷不是同一份。
pub(super) fn keyword_matches<'a>(papers: &'a [PaperBrief], needle: &str) -> Vec<(usize, &'a PaperBrief)> {
    papers
        .iter()
        .enumerate()
        .filter(|(_, paper)| {
            needle.is_empty()
                || paper.title.to_lowercase().contains(needle)
                || paper.region.to_lowercase().contains(needle)
        })
        .collect()
}

/// 卷列表的一行：`2023 年·选调·126 题·5 模块·建议 116 分钟  卷名`。
pub(super) fn paper_line(paper: &PaperBrief) -> String {
    format!(
        "{} 年·{}·{} 题·{} 模块·建议 {} 分钟  {}",
        paper.year,
        paper.region,
        paper.question_count,
        paper.modules.len(),
        paper_duration(paper),
        preview_chars(&paper.title, 40)
    )
}

fn paper_duration(paper: &PaperBrief) -> i64 {
    paper
        .duration_min
        .unwrap_or_else(|| duration_min(paper.question_count))
}

/// 列表与序号选择共用同一条排序：年份降序、卷名升序、地区兜底（三者合起来唯一）。
pub(super) async fn fetch_papers(db: &Db) -> Result<Vec<PaperBrief>> {
    Ok(db
        .client()
        .query(
            "SELECT id, title, year, region, question_count, duration_min, modules \
             FROM exam_paper ORDER BY year DESC, title ASC, region ASC",
        )
        .await?
        .take(0)?)
}

// ============================================================
// 表格屏（全屏 TUI）用的投影
// ============================================================

/// 套卷表格屏的一行。
///
/// `ordinal` 是**全表**序号（1 起），与 `papers` 列表里看到的编号、`paper <序号>`
/// 接受的选择器是同一套：`keyword_matches` 特意保留全表序号而不是过滤结果的序号，
/// 表格屏没有过滤，这里同样从全表计数，避免两处编号将来各走一边。
///
/// 标题在这里保持**原文**：截断要看终端宽度，属于渲染层的事（`tui::tables` 按显示宽度
/// 截断），数据层不该假装知道自己有多少列。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaperRow {
    /// 1 起的全表序号
    pub ordinal: usize,
    pub year: i64,
    pub region: String,
    pub question_count: i64,
    /// 建议分钟（卷上没写时按题量折算，与 `paper_duration` 同口径）
    pub minutes: i64,
    pub title: String,
}

/// 套卷列表（表格屏取数）：与 [`list_flow`] 同一排序、同一套序号。
pub async fn paper_rows(db: &Db) -> Result<Vec<PaperRow>> {
    let papers = fetch_papers(db).await?;
    Ok(papers
        .iter()
        .enumerate()
        .map(|(index, paper)| PaperRow {
            ordinal: index + 1,
            year: paper.year,
            region: paper.region.clone(),
            question_count: paper.question_count,
            minutes: paper_duration(paper),
            title: paper.title.clone(),
        })
        .collect())
}

/// 解析卷选择器（全表序号或关键词）。
///
/// 找不到 / 有歧义时已经把提示打进 `out`，返回 `None`；`action_hint` 决定提示里
/// 出现的动词（`开卷` / `看复盘`），保证两种入口的文案各自自然。
pub(super) async fn resolve_paper_id(
    db: &Db,
    selector: &str,
    out: &mut impl Write,
    action_hint: &str,
) -> Result<Option<RecordId>> {
    match selector.parse::<usize>() {
        Ok(index) => match pick_by_index(db, index).await? {
            Some(id) => Ok(Some(id)),
            None => {
                writeln!(out, "没有第 {index} 份卷（输入 papers 查看卷列表）")?;
                Ok(None)
            }
        },
        Err(_) => {
            let all = fetch_papers(db).await?;
            if all.is_empty() {
                writeln!(out, "没有匹配的卷。先运行 papers build 从题库生成套卷。")?;
                return Ok(None);
            }
            let needle = selector.to_lowercase();
            let matched = keyword_matches(&all, &needle);
            match matched.len() {
                0 => {
                    writeln!(out, "没有匹配“{selector}”的卷（输入 papers 查看卷列表）")?;
                    Ok(None)
                }
                1 => Ok(Some(matched[0].1.id.clone())),
                n => {
                    writeln!(out, "匹配到 {n} 份卷，请用序号指定：")?;
                    for (ordinal, paper) in &matched {
                        writeln!(out, "  {}. {}", ordinal + 1, paper_line(paper))?;
                    }
                    writeln!(out, "输入 paper <序号> {action_hint}（序号与 papers 列表一致）。")?;
                    Ok(None)
                }
            }
        }
    }
}

async fn pick_by_index(db: &Db, index: usize) -> Result<Option<RecordId>> {
    if index == 0 {
        return Ok(None);
    }
    let rows: Vec<PaperBrief> = db
        .client()
        .query(
            "SELECT id, title, year, region, question_count, duration_min, modules \
             FROM exam_paper ORDER BY year DESC, title ASC, region ASC \
             LIMIT 1 START $skip",
        )
        .bind(("skip", (index - 1) as i64))
        .await?
        .take(0)?;
    Ok(rows.into_iter().next().map(|paper| paper.id))
}
