//! `stats` 的打印层：只读聚合结果、只写字节。
//!
//! 取数见 [`super::fetch`]，聚合见 [`super::aggregate`]。

use super::aggregate::{
    fmt_ease, fmt_ratio, heat_cell, sparkline, thousands, AttemptStats, MonthBucket, PaperTotals,
    ReviewPanel,
};
use super::fetch::{AttemptRow, ImageCounts};
use super::TREND_DAYS;

use crate::db::ModuleCount;
use crate::ui::{self, display_width, pad_display};
use chrono::{DateTime, Duration, Local, NaiveDate, Utc};
use std::io::Write;

/// 区块标题（前面空一行，方便在 REPL 里跟别的命令输出分开）。
fn section(out: &mut impl Write, title: &str) -> std::io::Result<()> {
    ui::section(out, title)
}

/// 模块热力表：行是模块，列是月份，格子里是题量强度
pub(super) fn write_heat(
    out: &mut impl Write,
    rows: &[(String, Vec<i64>)],
    labels: &[String],
) -> std::io::Result<()> {
    if rows.is_empty() || labels.is_empty() {
        return Ok(());
    }
    let max = rows
        .iter()
        .flat_map(|(_, counts)| counts.iter().copied())
        .max()
        .unwrap_or(0);
    let label_width = rows
        .iter()
        .map(|(m, _)| display_width(m))
        .max()
        .unwrap_or(0);
    ui::section(out, &format!("模块热力（近 {} 个月 · 每月题量）", labels.len()))?;

    // 每个格子固定 3 列（" X "），表头也按 3 列对齐；月份只显示后两位
    let mut head = String::from("  ");
    head.push_str(&" ".repeat(label_width));
    head.push(' ');
    for label in labels {
        let short: String = label.chars().skip(5).collect(); // "2026-09" → "09"
        head.push_str(&format!("{short:>2} "));
    }
    writeln!(out, "{}", ui::paint(ui::Tone::Dim, &head))?;

    for (module, counts) in rows {
        let mut line = String::from("  ");
        line.push_str(&ui::pad_display(module, label_width));
        line.push(' ');
        for count in counts {
            // 颜色只包住字符本身，两边的空格留在外面，宽度才不会算歪
            line.push(' ');
            line.push_str(&paint_cell(heat_cell(*count, max)));
            line.push(' ');
        }
        writeln!(out, "{line}")?;
    }
    writeln!(out, "  {}", ui::paint(ui::Tone::Dim, "· 无 ░ 少 ▒ 中 ▓ 多 █ 最多"))?;
    Ok(())
}

/// 给热力格子配颜色（0 暗、最热一档高亮）
fn paint_cell(cell: char) -> String {
    let s = cell.to_string();
    match cell {
        '·' => ui::paint(ui::Tone::Dim, &s),
        '█' => ui::paint(ui::Tone::Accent, &s),
        '▓' => ui::paint(ui::Tone::Ok, &s),
        _ => s,
    }
}

/// 月度趋势：每行一个月的柱条 + 题量 + 正确率
pub(super) fn write_months(out: &mut impl Write, buckets: &[MonthBucket]) -> std::io::Result<()> {
    if buckets.is_empty() || buckets.iter().all(|b| b.total == 0) {
        return Ok(());
    }
    // 只画"有数据的第一月"到今天，避免前面一串空月份占版面
    let buckets = match buckets.iter().position(|b| b.total > 0) {
        Some(first) => &buckets[first..],
        None => return Ok(()),
    };
    let max = buckets.iter().map(|b| b.total).max().unwrap_or(1).max(1);
    ui::section(out, &format!("月度趋势（近 {} 个月）", buckets.len()))?;
    // 宽终端：题量条 + 正确率条并排；窄面板只留题量条，正确率降级成文字（避免折行）
    let wide = ui::terminal_width() >= 60;
    if wide {
        writeln!(
            out,
            "  {}",
            ui::paint(ui::Tone::Dim, "月份     题量           正确率")
        )?;
    }
    for b in buckets {
        let ratio = b.total as f64 / max as f64;
        let acc_ratio = if b.total > 0 {
            b.correct as f64 / b.total as f64
        } else {
            0.0
        };
        let acc = ui::pct(b.correct, b.total);
        let acc_text = ui::paint(
            if b.total == 0 {
                ui::Tone::Dim
            } else {
                ui::Tone::Accent
            },
            &format!("{acc:.1}%"),
        );
        if wide {
            writeln!(
                out,
                "  {} {} {:>4} 题  {} {}",
                ui::paint(ui::Tone::Dim, &b.label),
                ui::paint(ui::bar_tone(ratio), &ui::bar(ratio, 12)),
                b.total,
                ui::paint(
                    if b.total == 0 {
                        ui::Tone::Dim
                    } else {
                        ui::bar_tone(acc_ratio)
                    },
                    &ui::bar(acc_ratio, 12)
                ),
                acc_text
            )?;
        } else {
            writeln!(
                out,
                "  {} {} {:>4} 题 {}",
                ui::paint(ui::Tone::Dim, &b.label),
                ui::paint(ui::bar_tone(ratio), &ui::bar(ratio, 12)),
                b.total,
                acc_text
            )?;
        }
    }
    Ok(())
}

/// 近 7 日趋势：每天一条火花线（▁▂▃▄▅▆▇█ 按当日题量相对最大值）
pub(super) fn write_trend(
    out: &mut impl Write,
    attempts: &[AttemptRow],
    today: &str,
) -> std::io::Result<()> {
    let base = match NaiveDate::parse_from_str(today, "%Y-%m-%d") {
        Ok(d) => d,
        Err(_) => return Ok(()),
    };
    let mut counts: Vec<(String, i64)> = Vec::new();
    for back in (0..TREND_DAYS).rev() {
        let day = base - Duration::days(back);
        counts.push((day.format("%Y-%m-%d").to_string(), 0));
    }
    for row in attempts {
        let at: DateTime<Utc> = row.answered_at.into();
        let day = at.with_timezone(&Local).format("%Y-%m-%d").to_string();
        if let Some(slot) = counts.iter_mut().find(|(d, _)| *d == day) {
            slot.1 += 1;
        }
    }
    let max = counts.iter().map(|(_, n)| *n).max().unwrap_or(0);
    if max == 0 {
        return Ok(());
    }
    let spark = sparkline(&counts.iter().map(|(_, n)| *n).collect::<Vec<_>>());
    let today_n = counts.last().map(|(_, n)| *n).unwrap_or(0);
    writeln!(
        out,
        "  {} 近 {} 日 {} 今日 {} 题",
        ui::paint(ui::Tone::Accent, &spark),
        TREND_DAYS,
        ui::paint(ui::Tone::Dim, &format!("最多 {max} 题/天 ·")),
        today_n
    )
}

/// 题库：总题量 + 含图/无图 + 一行一个模块（显示宽度对齐，中文模块名才不会歪）。
pub(super) fn write_bank(
    out: &mut impl Write,
    bank: &[ModuleCount],
    images: ImageCounts,
) -> std::io::Result<()> {
    section(out, "题库")?;
    let total: i64 = bank.iter().map(|module| module.total).sum();
    writeln!(out, "  题量 {} · {} 模块", thousands(total), bank.len())?;
    if images.with_images > 0 || images.without_images > 0 {
        writeln!(
            out,
            "  含图 {} 题 · 无图 {} 题（随机模式默认跳过含图，-i 纳入）",
            thousands(images.with_images),
            thousands(images.without_images)
        )?;
    }
    if bank.is_empty() {
        writeln!(out, "  （题库为空：先导入题库再来统计）")?;
        return Ok(());
    }
    let name_width = bank
        .iter()
        .map(|module| display_width(&module.module))
        .max()
        .unwrap_or(0);
    let count_width = bank
        .iter()
        .map(|module| thousands(module.total).len())
        .max()
        .unwrap_or(0);
    let max_total = bank.iter().map(|m| m.total).max().unwrap_or(1).max(1);
    for module in bank {
        let ratio = module.total as f64 / max_total as f64;
        writeln!(
            out,
            "  {} {}  {}",
            ui::pad_display(&module.module, name_width),
            ui::pad_display_right(&thousands(module.total), count_width),
            ui::paint(ui::bar_tone(ratio * 0.8 + 0.2), &ui::bar(ratio, 12))
        )?;
    }
    Ok(())
}

/// 作答：两个窗口的 `题量/正确率`，近 7 日附带覆盖模块数。
pub(super) fn write_attempts(
    out: &mut impl Write,
    stats: &AttemptStats,
    modules: usize,
) -> std::io::Result<()> {
    section(out, "作答")?;
    let labels = ["近 24 小时", "近 7 日"];
    let width = labels
        .iter()
        .map(|label| display_width(label))
        .max()
        .unwrap_or(0)
        + 1;
    writeln!(
        out,
        "  {}{}",
        pad_display(labels[0], width),
        fmt_ratio(stats.day_right, stats.day_total)
    )?;
    let mut week = fmt_ratio(stats.week_right, stats.week_total);
    if stats.week_total > 0 && modules > 0 {
        week.push_str(&format!(" · 覆盖 {modules} 个模块"));
    }
    writeln!(out, "  {}{week}", pad_display(labels[1], width))
}

/// 复习面板：到期数 + 四档条数 + 平均 ease + 累计答错。
pub(super) fn write_review(out: &mut impl Write, panel: &ReviewPanel) -> std::io::Result<()> {
    section(out, "复习面板")?;
    writeln!(
        out,
        "  到期 {} 题 · learning {} · review {} · graduated {} · suspended {}",
        panel.due, panel.learning, panel.review, panel.graduated, panel.suspended
    )?;
    writeln!(
        out,
        "  平均 ease {} · 累计答错 {} 次",
        fmt_ease(panel.avg_ease()),
        panel.wrong_sum
    )?;
    if panel.total == 0 {
        writeln!(out, "  （暂无复习条目：练习或套卷答错一题就会自动入队）")?;
    }
    Ok(())
}

/// 错题本：错过的题数 + 最集中的模块。
pub(super) fn write_wrongbook(
    out: &mut impl Write,
    panel: &ReviewPanel,
    top: Option<&(String, i64)>,
    by_module: &[(String, i64)],
) -> std::io::Result<()> {
    section(out, "错题本")?;
    if panel.wrong_questions.is_empty() {
        return writeln!(out, "  暂无错题");
    }
    let wrong = panel.wrong_questions.len();
    match top {
        Some((module, count)) => {
            writeln!(out, "  {wrong} 题 · 最集中在 {module}（{count} 题）")?
        }
        None => writeln!(out, "  {wrong} 题")?,
    }
    if by_module.len() > 1 {
        let label_width = by_module
            .iter()
            .map(|(m, _)| display_width(m))
            .max()
            .unwrap_or(0);
        writeln!(
            out,
            "  {}",
            ui::paint(ui::Tone::Dim, "按模块：")
        )?;
        ui::bar_list(out, by_module, label_width, 12)?;
    }
    Ok(())
}

/// 套卷：已交卷份数 + 这些卷的累计作答与正确率。
pub(super) fn write_papers(out: &mut impl Write, totals: &PaperTotals) -> std::io::Result<()> {
    section(out, "套卷")?;
    writeln!(
        out,
        "  已交卷 {} 份 · 累计作答 {}",
        totals.count,
        fmt_ratio(totals.correct, totals.answered)
    )
}

/// 连续刷题天数。
pub(super) fn write_streak(out: &mut impl Write, streak: i64) -> std::io::Result<()> {
    section(out, "连续刷题")?;
    if streak > 0 {
        writeln!(out, "  连续 {streak} 天")
    } else {
        writeln!(out, "  连续 0 天（今天和昨天都没有作答）")
    }
}

/// 收尾提示：有到期复习就引导去复习，否则引导去练习。
pub(super) fn write_hint(out: &mut impl Write, due: i64) -> std::io::Result<()> {
    writeln!(out)?;
    if due > 0 {
        writeln!(out, "提示：输入 review 开始复习")
    } else {
        writeln!(out, "提示：输入 practice <模块> 开始练习")
    }
}
