//! 终端展示层：颜色、框线、进度条、徽标，以及题面/判分反馈的排版。
//!
//! # 设计原则
//! - **信息优先**：颜色只做层级与状态提示，不刷屏；关掉颜色（`NO_COLOR` / 非终端）
//!   之后排版依然成立，靠框线与对齐撑住结构。
//! - **中文对齐**：所有补空格走 [`display_width`]（CJK 占两列，按 grapheme 聚类算，
//!   emoji 组合序列也算对），不用 `{:<10}`。
//! - **宽度可显式传入**：`*_at` 系列不碰全局终端宽度，供全屏界面按面板宽度渲染；
//!   老函数（[`rule`] / [`show_question`] / [`summary_card`]）保留为「按终端宽度」的薄包装。
//! - **几乎零依赖**：颜色是裸 ANSI SGR，终端宽度走 `libc::ioctl`，宽度计量用 `unicode-width`
//!   （与 ratatui 同一口径，避免两套宽度算法在宽字符上打架）。
//!
//! # 能关掉
//! `NO_COLOR` 环境变量、`TERM=dumb`、或 stdout 不是终端时自动降级为纯文本；
//! 也可以用 [`set_color_override`] 强制（测试与截图用）。

use crate::render::html_to_text;
use shuati_core::model::Question;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicI8, Ordering};
use std::sync::OnceLock;
use unicode_width::UnicodeWidthStr;

// ============================================================
// 颜色
// ============================================================

/// 语义色：每处调用表达"这是什么"而不是"我要什么颜色"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// 标题/强调文字（加粗）
    Title,
    /// 装饰性强调（青）
    Accent,
    /// 正确、成功（绿）
    Ok,
    /// 错误、危险（红）
    Bad,
    /// 提醒、过渡态（黄）
    Warn,
    /// 次要信息（暗）
    Dim,
}

const RESET: &str = "\x1b[0m";

impl Tone {
    fn sgr(self) -> &'static str {
        match self {
            Tone::Title => "\x1b[1m",
            Tone::Accent => "\x1b[36m",
            Tone::Ok => "\x1b[32m",
            Tone::Bad => "\x1b[31m",
            Tone::Warn => "\x1b[33m",
            Tone::Dim => "\x1b[2m",
        }
    }
}

/// -1 = 自动探测，0 = 强制关闭，1 = 强制开启
static COLOR_OVERRIDE: AtomicI8 = AtomicI8::new(-1);

/// 颜色开关（缓存一次；`NO_COLOR` / `TERM=dumb` / 非终端都关）
pub fn color_enabled() -> bool {
    let forced = COLOR_OVERRIDE.load(Ordering::Relaxed);
    match forced {
        0 => false,
        1 => true,
        _ => *COLOR_AUTO.get_or_init(|| {
            if std::env::var_os("NO_COLOR").is_some() {
                return false;
            }
            if std::env::var("TERM").map(|t| t == "dumb").unwrap_or(false) {
                return false;
            }
            io::stdout().is_terminal()
        }),
    }
}

static COLOR_AUTO: OnceLock<bool> = OnceLock::new();

/// 测试/截图用：强制颜色开关（`None` 恢复自动）
pub fn set_color_override(on: Option<bool>) {
    COLOR_OVERRIDE.store(match on {
        Some(true) => 1,
        Some(false) => 0,
        None => -1,
    }, Ordering::Relaxed);
}

/// 给一段文字上色；颜色关闭时原样返回。
pub fn paint(tone: Tone, text: &str) -> String {
    if !color_enabled() || text.is_empty() {
        return text.to_string();
    }
    format!("{}{}{}", tone.sgr(), text, RESET)
}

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

/// 带颜色的进度条：>=80% 绿、>=60% 青、>=40% 黄、其余红
pub fn bar_tone(ratio: f64) -> Tone {
    if ratio >= 0.8 {
        Tone::Ok
    } else if ratio >= 0.6 {
        Tone::Accent
    } else if ratio >= 0.4 {
        Tone::Warn
    } else {
        Tone::Bad
    }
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
// 题面与判分
// ============================================================

/// 题型中文标签
pub fn type_label(q: &Question) -> &'static str {
    match q.qtype.as_str() {
        "multiple" => "多选",
        "judge" => "判断",
        _ => "单选",
    }
}

fn type_tone(q: &Question) -> Tone {
    match q.qtype.as_str() {
        "multiple" => Tone::Warn,
        "judge" => Tone::Accent,
        _ => Tone::Accent,
    }
}

/// 题干单行摘要（列表用；按字符截断，不切断中文）
pub fn stem_preview(q: &Question, max_chars: usize) -> String {
    let text = html_to_text(&q.stem).replace('\n', " ");
    let t = text.trim();
    if t.chars().count() <= max_chars {
        return t.to_string();
    }
    let head: String = t.chars().take(max_chars).collect();
    format!("{head}…")
}

/// 题面：分隔线 + 题头（模块 / 题型 / 题号 / 附加信息）+ 题干 + 选项。
///
/// `idx` 从 1 起（无限模式没有总数时 `total` 传 0）。按终端宽度渲染。
pub fn show_question(
    out: &mut impl Write,
    idx: usize,
    total: usize,
    q: &Question,
    extra: &str,
) -> io::Result<()> {
    show_question_at(out, idx, total, q, extra, terminal_width().min(78))
}

/// 按**给定宽度**渲染题面（全屏答题页用，不碰全局终端宽度）。
pub fn show_question_at(
    out: &mut impl Write,
    idx: usize,
    total: usize,
    q: &Question,
    extra: &str,
    width: usize,
) -> io::Result<()> {
    let mut left = vec![q.module.clone()];
    if q.has_images() {
        left.push("含图".to_string());
    }
    let head_left = left.join(" · ");
    let mut head_right: Vec<String> = Vec::new();
    if total > 0 {
        head_right.push(format!("第 {idx}/{total} 题"));
    } else {
        head_right.push(format!("第 {idx} 题"));
    }
    if !extra.is_empty() {
        head_right.push(extra.trim_start_matches(" · ").to_string());
    }
    let head_right = head_right.join(" · ");

    writeln!(out)?;
    writeln!(
        out,
        "{}",
        rule_line(&head_left, &head_right, width)
    )?;
    writeln!(out, "{} {}", badge(type_label(q), type_tone(q)), paint(Tone::Dim, &q.module))?;
    writeln!(out, "{}", html_to_text(&q.stem))?;
    writeln!(out)?;
    for o in &q.options {
        writeln!(
            out,
            "  {} {}",
            paint(Tone::Accent, &o.key),
            html_to_text(&o.text)
        )?;
    }
    Ok(())
}

/// 把选项 key 列表渲染成 `B. 文本 / D. 文本`（找不到文本就用 key 本身）。
/// 判分反馈与套卷复盘共用，保证"你选了什么"在两处写法一致。
pub fn format_answer(q: &Question, keys: &[String]) -> String {
    labels_for(q, keys)
}

fn labels_for(q: &Question, keys: &[String]) -> String {
    let texts: Vec<String> = keys
        .iter()
        .map(|k| match q.options.iter().find(|o| &o.key == k) {
            Some(o) => format!("{}. {}", k, html_to_text(&o.text)),
            None => k.clone(),
        })
        .collect();
    if texts.is_empty() {
        "（未选）".into()
    } else {
        texts.join(" / ")
    }
}

/// 判分反馈：`✓ 正确` / `✗ 错误 · 你选 B，正确 A` + 解析
pub fn show_verdict(
    out: &mut impl Write,
    q: &Question,
    chosen: &[String],
    correct: bool,
) -> io::Result<()> {
    if correct {
        writeln!(out, "{} {}", paint(Tone::Ok, "✓ 正确"), labels_for(q, chosen))?;
    } else {
        writeln!(
            out,
            "{} 你选 {}，正确 {}",
            paint(Tone::Bad, "✗ 错误"),
            labels_for(q, chosen),
            paint(Tone::Ok, &labels_for(q, &q.answer))
        )?;
    }
    if let Some(exp) = &q.explanation {
        let text = html_to_text(exp);
        if !text.trim().is_empty() {
            writeln!(out, "  {} {}", paint(Tone::Dim, "解析"), text)?;
        }
    }
    Ok(())
}

/// 回合结束卡片：分隔线 + 题量/正确率(带条)/用时
pub fn summary_card(
    out: &mut impl Write,
    title: &str,
    total: i64,
    answered: i64,
    correct: i64,
    elapsed_ms: u64,
) -> io::Result<()> {
    summary_card_at(
        out,
        title,
        total,
        answered,
        correct,
        elapsed_ms,
        terminal_width().min(78),
    )
}

/// 按**给定宽度**渲染回合结束卡片（全屏界面用，不碰全局终端宽度）。
#[allow(clippy::too_many_arguments)] // 计数 + 用时 + 宽度各自独立，拆结构体只会多一层解包
pub fn summary_card_at(
    out: &mut impl Write,
    title: &str,
    total: i64,
    answered: i64,
    correct: i64,
    elapsed_ms: u64,
    width: usize,
) -> io::Result<()> {
    let acc = pct(correct, answered);
    let ratio = if answered > 0 {
        correct as f64 / answered as f64
    } else {
        0.0
    };
    writeln!(out)?;
    rule_at(out, title, &fmt_clock(elapsed_ms / 1000), width)?;
    writeln!(
        out,
        "  题量 {} · 答 {} · 对 {}",
        paint(Tone::Title, &total.to_string()),
        answered,
        paint(Tone::Ok, &correct.to_string())
    )?;
    writeln!(
        out,
        "  正确率 {} {}",
        paint(bar_tone(ratio), &bar(ratio, 22)),
        paint(Tone::Title, &format!("{acc:.1}%"))
    )?;
    if answered > 0 {
        let avg = elapsed_ms as f64 / 1000.0 / answered as f64;
        writeln!(
            out,
            "  {}",
            paint(Tone::Dim, &format!("平均 {avg:.1} 秒/题"))
        )?;
    }
    Ok(())
}

/// 秒 → `mm:ss` / `h:mm:ss`
pub fn fmt_clock(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, secs % 3600 / 60, secs % 60)
    } else {
        format!("{:02}:{:02}", secs / 60, secs % 60)
    }
}

// ============================================================
// 宽度与文字
// ============================================================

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

#[cfg(test)]
mod tests {
    use super::*;
    use shuati_core::model::QuestionOption;

    fn q(stem: &str, qtype: &str, answer: &[&str], opts: &[(&str, &str)]) -> Question {
        Question {
            id: None,
            module: "常识判断".into(),
            qtype: qtype.into(),
            stem: stem.into(),
            options: opts
                .iter()
                .map(|(k, t)| QuestionOption {
                    key: k.to_string(),
                    text: t.to_string(),
                })
                .collect(),
            answer: answer.iter().map(|s| s.to_string()).collect(),
            explanation: None,
            sources: vec![],
            weight: 1,
            tags: vec![],
            images: vec![],
            hash: String::new(),
            dup_candidates: vec![],
            qid: None,
            material_id: None,
        }
    }

    #[test]
    fn type_labels_cover_three_forms() {
        assert_eq!(type_label(&q("", "single", &["A"], &[])), "单选");
        assert_eq!(type_label(&q("", "multiple", &["A"], &[])), "多选");
        assert_eq!(type_label(&q("", "judge", &["A"], &[])), "判断");
        assert_eq!(type_label(&q("", "weird", &["A"], &[])), "单选");
    }

    #[test]
    fn stem_preview_truncates_by_chars_and_strips_tags() {
        let long = "<p>甲乙丙丁戊己庚辛</p>";
        assert_eq!(
            stem_preview(&q(long, "single", &["A"], &[]), 4),
            "甲乙丙丁…"
        );
        assert_eq!(
            stem_preview(&q("<p>短题干</p>", "single", &["A"], &[]), 10),
            "短题干"
        );
    }

    #[test]
    fn show_question_renders_rule_badge_and_options() {
        set_color_override(Some(false));
        let mut buf = Vec::new();
        let item = q(
            "<p>题干</p>",
            "multiple",
            &["A", "C"],
            &[("A", "甲"), ("B", "乙"), ("C", "丙")],
        );
        show_question(&mut buf, 3, 10, &item, "已用 00:47").unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("── 常识判断 ──"), "{text}");
        assert!(text.contains("第 3/10 题 · 已用 00:47"), "{text}");
        assert!(text.contains("[多选]"), "{text}");
        assert!(text.contains("  A 甲"), "{text}");
        assert!(text.contains("  C 丙"), "{text}");
        // 含图题要标出来
        let mut img = q("<p>x</p>", "single", &["A"], &[("A", "甲")]);
        img.images = vec!["images/a.png".into()];
        let mut buf = Vec::new();
        show_question(&mut buf, 1, 1, &img, "").unwrap();
        assert!(String::from_utf8(buf).unwrap().contains("含图"));
        set_color_override(None);
    }

    #[test]
    fn verdict_shows_correct_and_wrong_paths() {
        set_color_override(Some(false));
        let item = q(
            "s",
            "multiple",
            &["A", "C"],
            &[("A", "甲"), ("B", "乙"), ("C", "丙")],
        );

        let mut buf = Vec::new();
        show_verdict(&mut buf, &item, &["A".into(), "C".into()], true).unwrap();
        let ok = String::from_utf8(buf).unwrap();
        assert!(ok.contains("✓ 正确"), "{ok}");
        assert!(ok.contains("A. 甲 / C. 丙"), "{ok}");

        let mut buf = Vec::new();
        show_verdict(&mut buf, &item, &["B".into()], false).unwrap();
        let bad = String::from_utf8(buf).unwrap();
        assert!(bad.contains("✗ 错误"), "{bad}");
        assert!(bad.contains("你选 B. 乙"), "{bad}");
        assert!(bad.contains("正确 A. 甲 / C. 丙"), "{bad}");
        set_color_override(None);
    }

    #[test]
    fn verdict_prints_explanation_only_when_present() {
        set_color_override(Some(false));
        let mut item = q("s", "single", &["A"], &[("A", "甲")]);
        item.explanation = Some("<p>因为如此</p>".into());
        let mut buf = Vec::new();
        show_verdict(&mut buf, &item, &["A".into()], true).unwrap();
        assert!(String::from_utf8(buf).unwrap().contains("解析 因为如此"));

        item.explanation = Some("<p>  </p>".into());
        let mut buf = Vec::new();
        show_verdict(&mut buf, &item, &["A".into()], true).unwrap();
        assert!(!String::from_utf8(buf).unwrap().contains("解析"));
        set_color_override(None);
    }

    #[test]
    fn bar_fills_proportionally_and_clamps() {
        assert_eq!(bar(0.0, 4), "░░░░");
        assert_eq!(bar(1.0, 4), "████");
        assert_eq!(bar(0.5, 4), "██░░");
        assert_eq!(bar(2.0, 4), "████", "超界要钳住");
        assert_eq!(bar(-1.0, 4), "░░░░");
        // 宽度为 0 也要能画（不能 panic）
        assert_eq!(bar(0.5, 0), "█");
    }

    #[test]
    fn bar_tone_bands() {
        assert_eq!(bar_tone(0.9), Tone::Ok);
        assert_eq!(bar_tone(0.7), Tone::Accent);
        assert_eq!(bar_tone(0.5), Tone::Warn);
        assert_eq!(bar_tone(0.1), Tone::Bad);
    }

    #[test]
    fn rule_line_never_exceeds_narrow_widths() {
        // 80 列：标题 + 右侧都在
        let full = rule_line("检索「洲际导弹」", "1 题 · 题干 + 标签 · 181 ms", 80);
        assert_eq!(display_width(&full), 80);
        assert!(full.contains("检索"));
        // 50 列：右侧放不下 → 丢右侧，只保标题
        let mid = rule_line("检索「洲际导弹」", "1 题 · 题干 + 标签 · 181 ms", 50);
        assert_eq!(display_width(&mid), 50, "{mid}");
        assert!(mid.contains("检索"), "{mid}");
        assert!(!mid.contains("181 ms"), "右侧应被丢弃：{mid}");
        // 24 列（最窄）：标题也放不下 → 截断，但绝不超过宽度
        let tight = rule_line("这是一个很长的标题不该撑破面板", "", 24);
        assert!(display_width(&tight) <= 24, "{tight}（{}）", display_width(&tight));
        // 纯线也不能超宽
        assert_eq!(display_width(&rule_line("", "", 30)), 30);
    }

    #[test]
    fn rule_line_aligns_to_width_even_with_cjk() {
        let line = rule_line("常识判断", "第 3/10 题", 40);
        assert_eq!(display_width(&line), 40, "{line}");
        // 标题为空 = 纯线
        assert_eq!(display_width(&rule_line("", "", 30)), 30);
    }

    #[test]
    fn colors_off_by_default_in_tests_and_paint_is_plain() {
        set_color_override(Some(false));
        assert_eq!(paint(Tone::Ok, "好"), "好");
        set_color_override(Some(true));
        assert!(paint(Tone::Ok, "好").contains("\x1b[32m"));
        set_color_override(None);
    }

    #[test]
    fn summary_card_reports_counts_and_rate() {
        set_color_override(Some(false));
        let mut buf = Vec::new();
        summary_card(&mut buf, "本轮结束", 10, 10, 7, 372_000).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("题量 10 · 答 10 · 对 7"), "{text}");
        assert!(text.contains("70.0%"), "{text}");
        // 372s → 06:12；10 题平均 37.2 秒/题
        assert!(text.contains("06:12"), "{text}");
        assert!(text.contains("平均 37.2 秒/题"), "{text}");
        set_color_override(None);
    }

    #[test]
    fn fmt_clock_covers_minutes_and_hours() {
        assert_eq!(fmt_clock(0), "00:00");
        assert_eq!(fmt_clock(59), "00:59");
        assert_eq!(fmt_clock(754), "12:34");
        assert_eq!(fmt_clock(3723), "1:02:03");
    }

    #[test]
    fn display_width_counts_cjk_as_two_columns() {
        assert_eq!(display_width("abc"), 3);
        assert_eq!(display_width("模块"), 4);
        assert_eq!(display_width("言语理解与表达"), 14);
        assert_eq!(display_width(""), 0);
        assert_eq!(display_width("（一）"), 6);
    }

    #[test]
    fn pad_display_aligns_by_display_width_not_char_count() {
        assert_eq!(pad_display("常识判断", 10), "常识判断  ");
        assert_eq!(pad_display("abc", 5), "abc  ");
        assert_eq!(pad_display("言语理解与表达", 10), "言语理解与表达");
        assert_eq!(pad_display_right("对", 4), "  对");
        assert_eq!(pad_display_right("20", 4), "  20");
    }

    #[test]
    fn report_rows_line_up_regardless_of_cjk() {
        let rows = ["判断推理", "言语理解与表达", "常识判断"];
        let col: Vec<usize> = rows
            .iter()
            .map(|m| display_width(&pad_display(m, 14)))
            .collect();
        assert!(col.iter().all(|w| *w == 14), "{col:?}");
    }

    #[test]
    fn pct_is_zero_safe() {
        assert_eq!(pct(0, 0), 0.0);
        assert!((pct(3, 4) - 75.0).abs() < 1e-9);
    }

    #[test]
    fn display_width_counts_emoji_clusters_not_code_points() {
        // 基字符 + 肤色修饰符：整簇 2 列（逐 char 求和会算成 4）
        assert_eq!(display_width("\u{1F44D}\u{1F3FD}"), 2);
        // ZWJ 家庭序列：整簇 2 列（逐 char 求和会算成 8）
        assert_eq!(display_width("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}"), 2);
        // 组合音标不额外占列
        assert_eq!(display_width("e\u{0301}"), 1);
    }

    #[test]
    fn explicit_width_functions_ignore_the_terminal() {
        // 面板宽度由调用方给，与 SHUATI_WIDTH / ioctl 无关
        set_color_override(Some(false));
        let mut buf = Vec::new();
        rule_at(&mut buf, "面板", "12 行", 40).unwrap();
        let line = String::from_utf8(buf).unwrap();
        assert_eq!(display_width(line.trim_end_matches('\n')), 40, "{line}");

        let mut buf = Vec::new();
        summary_card_at(&mut buf, "本轮结束", 10, 10, 7, 372_000, 50).unwrap();
        let text = String::from_utf8(buf).unwrap();
        let rule_line = text.lines().find(|l| l.contains("本轮结束")).unwrap();
        assert_eq!(display_width(rule_line), 50, "{rule_line}");
        set_color_override(None);
    }
}
