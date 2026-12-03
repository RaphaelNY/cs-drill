//! 版面与文字宽度：终端宽度、框线、进度条、键值对，以及 CJK 对齐用的宽度函数。
//!
//! 所有宽度都按显示宽度算（CJK 占两列）；`*_at` 系列接受显式宽度，
//! [`terminal_width`] 每次调用重新取，分屏 / 拉窗后立即跟随。

use super::color::{bar_tone, paint, Tone};
use std::io::{self, Write};
use unicode_width::UnicodeWidthStr;

// ============================================================
// 版面
// ============================================================

/// 终端宽度（列）。
///
/// **每次调用都重新取**：tmux / 终端里分屏或拉伸窗口后立即跟随，不会停留在启动那一刻的宽度。
/// 取值顺序：`SHUATI_WIDTH`（显式覆盖，测试/`tmux display-popup` 用）→ `ioctl(TIOCGWINSZ)`
/// → `COLUMNS` → 80，最后钳在 `[MIN_WIDTH, 120]`。
pub fn terminal_width() -> usize {
    if let Some(w) = std::env::var("SHUATI_WIDTH")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    {
        return w.clamp(MIN_WIDTH, 120);
    }
    // SAFETY: `ioctl(TIOCGWINSZ)` 只写我们传入的 `winsize`；失败返回非 0 时丢弃结果。
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 {
            return (ws.ws_col as usize).clamp(MIN_WIDTH, 120);
        }
    }
    std::env::var("COLUMNS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(80)
        .clamp(MIN_WIDTH, 120)
}

/// 太窄的终端（tmux 竖分屏、窄浮窗）也还能用；低于这个宽度就别再画框线了
const MIN_WIDTH: usize = 24;

/// 一条横向分隔线：`── 标题 ──────── 右侧 ──`。
///
/// 宽度不够时按「保留标题 → 丢掉右侧 → 截断标题」三级降级，保证**永远不会超出面板宽度**
/// （tmux 里超宽会折行，看上去像排版坏了）。
pub fn rule_line(left: &str, right: &str, width: usize) -> String {
    let w = width.max(MIN_WIDTH);
    let build = |left: &str, right: &str| -> Option<String> {
        let head = if left.is_empty() {
            "────".to_string()
        } else {
            format!("── {left} ")
        };
        let tail = if right.is_empty() {
            String::new()
        } else {
            format!(" {right} ──")
        };
        let used = display_width(&head) + display_width(&tail);
        if used + 3 > w {
            return None;
        }
        Some(format!("{head}{}{tail}", "─".repeat(w - used)))
    };
    if let Some(line) = build(left, right) {
        return line;
    }
    if let Some(line) = build(left, "") {
        return line;
    }
    // 标题本身都放不下：截到能放下，再补最少 3 个横线
    let mut head = format!("── {left} ");
    while display_width(&head) > w.saturating_sub(1) {
        let mut chars: Vec<char> = head.chars().collect();
        if chars.len() <= 5 {
            break;
        }
        chars.pop();
        head = chars.into_iter().collect();
    }
    let fill = w.saturating_sub(display_width(&head)).max(1);
    format!("{head}{}", "─".repeat(fill))
}

/// 打一条分隔线（按终端宽度）
pub fn rule(out: &mut impl Write, left: &str, right: &str) -> io::Result<()> {
    rule_at(out, left, right, terminal_width().min(78))
}

/// 按**给定宽度**打一条分隔线（全屏界面按面板宽度渲染用，不碰全局终端宽度）。
pub fn rule_at(out: &mut impl Write, left: &str, right: &str, width: usize) -> io::Result<()> {
    writeln!(out, "{}", paint(Tone::Dim, &rule_line(left, right, width)))
}

/// 区块标题：`▎ 题库`
pub fn section(out: &mut impl Write, title: &str) -> io::Result<()> {
    writeln!(
        out,
        "\n{}",
        paint(Tone::Title, &format!("▎ {title}"))
    )
}

/// 两列键值：`  到期      12 题`
pub fn kv(out: &mut impl Write, key: &str, value: &str, key_width: usize) -> io::Result<()> {
    writeln!(out, "  {}{}", paint(Tone::Dim, &pad_display(key, key_width)), value)
}

/// 进度条：`████████░░░░`（ratio 超界会被钳）
pub fn bar(ratio: f64, width: usize) -> String {
    let width = width.max(1);
    let filled = ((ratio.clamp(0.0, 1.0)) * width as f64).round() as usize;
    let mut s = String::new();
    s.push_str(&"█".repeat(filled));
    s.push_str(&"░".repeat(width - filled));
    s
}

/// 徽标：`[单选]`
pub fn badge(text: &str, tone: Tone) -> String {
    paint(tone, &format!("[{text}]"))
}

/// 一组「标签 + 数量」的横条列表（数量最大的那条满格），用于错题本按模块分布这类地方。
///
/// `items` 原样按传入顺序打印（调用方负责排序），空列表什么都不画。
pub fn bar_list(
    out: &mut impl Write,
    items: &[(String, i64)],
    label_width: usize,
    bar_width: usize,
) -> io::Result<()> {
    let max = items.iter().map(|(_, n)| *n).max().unwrap_or(0);
    if max <= 0 {
        return Ok(());
    }
    for (label, count) in items {
        let ratio = *count as f64 / max as f64;
        writeln!(
            out,
            "  {} {} {}",
            paint(Tone::Dim, &pad_display(label, label_width)),
            pad_display_right(&count.to_string(), 3),
            paint(bar_tone(ratio), &bar(ratio, bar_width))
        )?;
    }
    Ok(())
}

/// 一行状态条：`第 3/10 题 · 已用 00:47 · 正确率 66%`
pub fn status_line(parts: &[String]) -> String {
    paint(Tone::Dim, &parts.join(" · "))
}

// ============================================================
// 时间、百分比与显示宽度
// ============================================================

/// 秒 → `mm:ss` / `h:mm:ss`
pub fn fmt_clock(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, secs % 3600 / 60, secs % 60)
    } else {
        format!("{:02}:{:02}", secs / 60, secs % 60)
    }
}

/// 一行进度条式的百分比（用于统计输出，避免各处重复算）
pub fn pct(part: i64, total: i64) -> f64 {
    if total > 0 {
        part as f64 / total as f64 * 100.0
    } else {
        0.0
    }
}

/// 终端显示宽度：按 **grapheme 聚类** 量，CJK 与全角符号占 2 列，其余占 1 列。
///
/// 走 `unicode-width`（与 ratatui 同一口径）：组合 emoji（👍🏽）与 ZWJ 序列（👨‍👩‍👧）
/// 按整簇算 2 列，不会像逐 `char` 求和那样算成 4–8 列。
/// `format!("{:<10}")` 按字符数补空格，中文列会歪，所以表格一律走这个。
pub fn display_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// 按显示宽度左对齐补空格
pub fn pad_display(s: &str, width: usize) -> String {
    let mut out = s.to_string();
    for _ in display_width(s)..width {
        out.push(' ');
    }
    out
}

/// 按显示宽度右对齐（前面补空格）
pub fn pad_display_right(s: &str, width: usize) -> String {
    let mut out = String::new();
    for _ in display_width(s)..width {
        out.push(' ');
    }
    out.push_str(s);
    out
}
