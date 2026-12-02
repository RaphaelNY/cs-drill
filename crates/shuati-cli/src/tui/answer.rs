//! 答题屏：题干 / 选项 / 同帧判分 / 解析 / 回合小结。
//!
//! 只负责画与状态表达，不碰数据库；会话推进在 [`crate::tui::drill`]。
//!
//! 版式对齐 `docs/research/mockup/02-drill.png`（作答）与 `03-verdict.png`（判分）：
//! 标题行（题号 / 总用时）→ 进度行 → 题目面板 →（判分态）判分行 + 解析面板 → 底栏两行。
//! 120×34 是基准，80×24 起自适应：空间不够时先收起整个解析面板，再收起徽标与空行，
//! 题干与选项始终优先；任何尺寸都不越界、不 panic。

use std::time::Duration;

use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph, Wrap};
use ratatui::Frame;
use shuati_core::model::Question;

use crate::render::html_to_text;
use crate::ui;

use super::theme;

/// 进度条格数（`▰ / ▱`）。
const PROGRESS_CELLS: usize = 10;
/// 面板内左右留白：题干与徽标从这条线开始。
const PAD: u16 = 2;
/// 选项正文与行尾标记之间的空档。
const TAG_GAP: u16 = 2;
/// 判分态里题目面板至少保留的行数；放不下就不画解析面板。
const QUESTION_MIN_H: u16 = 7;
/// 行尾标记留给选项正文的最少列数；比它还窄就整体不标。
const TEXT_MIN_W: u16 = 12;

/// 答题屏的两种状态（回合小结单独一张卡）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerState {
    /// 正在作答：`selected` 是多选已勾选的 key（顺序按勾选先后）
    Asking { selected: Vec<String> },
    /// 已判分
    Judged {
        chosen: Vec<String>,
        correct: bool,
        elapsed_ms: u64,
    },
}

/// 一帧答题屏需要的全部输入。
pub struct AnswerView<'a> {
    pub title: &'a str,
    /// 1 起
    pub index: usize,
    pub total: usize,
    pub elapsed_total: Duration,
    pub question: &'a Question,
    pub state: &'a AnswerState,
    pub favorite: bool,
    /// 复习模式：判分后等四档反馈（底栏改成 a/h/g/e）
    pub grade_prompt: bool,
    /// 是否展开解析（`e` 切换；关掉时不画解析面板，题目占满空间）
    pub show_explanation: bool,
    /// 状态行左侧文本（如「已记录 · SM-2 下次 明天」）
    pub status: &'a str,
}

/// 回合小结卡片。
pub struct SummaryView<'a> {
    pub title: &'a str,
    /// 本场题目总数（跳过也会计入，所以可能大于 `answered`）
    pub total: usize,
    pub answered: usize,
    pub correct: usize,
    pub elapsed: Duration,
}

/// 画一帧答题屏。
pub fn draw(frame: &mut Frame, area: Rect, view: &AnswerView<'_>) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    // 整屏底色（设计稿 #15161c，不是终端默认黑）
    frame.render_widget(Block::default().style(theme::page_bg()), area);

    let [title_row, progress_row, rest] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(area);
    draw_title(frame, title_row, view);
    draw_progress(frame, progress_row, view);
    if rest.height == 0 {
        return;
    }

    // 底栏固定两行：键位提示 + 状态行；只剩一行时先保键位。
    let bottom_h = rest.height.min(2);
    let [main, bottom] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(bottom_h)]).areas(rest);
    if bottom_h >= 2 {
        let [hint_row, status_row] =
            Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(bottom);
        draw_hints(frame, hint_row, view);
        draw_status(frame, status_row, view);
    } else {
        draw_hints(frame, bottom, view);
    }
    if main.height > 0 {
        draw_main(frame, main, view);
    }
}

/// 画回合小结。
pub fn draw_summary(frame: &mut Frame, area: Rect, view: &SummaryView<'_>) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    frame.render_widget(Block::default().style(theme::page_bg()), area);

    let lines = summary_lines(view);
    let card_h = as_u16(lines.len()) + 2; // 上下边框
    let card_w = area.width.saturating_sub(8).min(56);
    // 太窄 / 太矮：不画卡片边框，直接把内容居中铺在整屏上。
    if card_w < 20 || card_h > area.height {
        frame.render_widget(Paragraph::new(lines).alignment(Alignment::Center), area);
        return;
    }

    let card = Rect::new(
        area.x + (area.width - card_w) / 2,
        area.y + (area.height - card_h) / 2,
        card_w,
        card_h,
    );
    let block = panel(None, true);
    let inner = block.inner(card);
    frame.render_widget(block, card);
    if inner.width < 4 || inner.height == 0 {
        return;
    }
    let content = Rect {
        x: inner.x + PAD,
        width: inner.width.saturating_sub(PAD * 2),
        ..inner
    };
    if content.width == 0 {
        return;
    }
    frame.render_widget(Paragraph::new(lines).alignment(Alignment::Center), content);
}

// ============================================================
// 标题行 / 进度行
// ============================================================

fn draw_title(frame: &mut Frame, area: Rect, view: &AnswerView<'_>) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let left = Line::from(Span::styled(view.title.to_string(), theme::title()));

    let mut right_spans = Vec::with_capacity(7);
    if view.favorite {
        right_spans.push(Span::styled("★", theme::number()));
        right_spans.push(Span::raw("  "));
    }
    right_spans.extend([
        Span::styled("第 ", theme::muted()),
        Span::styled(view.index.to_string(), theme::number()),
    ]);
    // 无限模式（total = 0）没有分母，别写成「第 3/0 题」。
    if view.total > 0 {
        right_spans.push(Span::styled("/", theme::muted()));
        right_spans.push(Span::styled(view.total.to_string(), theme::number()));
    }
    right_spans.extend([
        Span::styled(" 题 · 用时 ", theme::muted()),
        Span::styled(mmss(view.elapsed_total.as_secs()), theme::number()),
    ]);
    let right = Line::from(right_spans);

    let right_w = as_u16(line_width(&right)).min(area.width);
    let [left_area, right_area] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(right_w)]).areas(area);
    frame.render_widget(Paragraph::new(left), left_area);
    frame.render_widget(Paragraph::new(right), right_area);
}

fn draw_progress(frame: &mut Frame, area: Rect, view: &AnswerView<'_>) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let counter = if view.total > 0 {
        format!("{}/{}", view.index, view.total)
    } else {
        format!("第 {} 题", view.index)
    };
    let counter_w = as_u16(ui::display_width(&counter)).min(area.width);
    let [bar_area, counter_area] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(counter_w)]).areas(area);

    if view.total == 0 {
        // 无限模式：没有总量就没有进度条，只留一句「无限」。
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled("∞ 无限模式", theme::muted()))),
            bar_area,
        );
    } else {
        let (filled, empty) = bar_split(ratio_of(view.index, view.total), PROGRESS_CELLS);
        let mut spans = Vec::with_capacity(2);
        if filled > 0 {
            spans.push(Span::styled("▰".repeat(filled), theme::bar()));
        }
        if empty > 0 {
            spans.push(Span::styled("▱".repeat(empty), theme::muted()));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), bar_area);
    }
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(counter, theme::number()))),
        counter_area,
    );
}

// ============================================================
// 主体：题目面板（+ 判分行 + 解析面板）
// ============================================================

fn draw_main(frame: &mut Frame, area: Rect, view: &AnswerView<'_>) {
    let judged = matches!(view.state, AnswerState::Judged { .. });
    // 解析只在判分态、且题干真的带解析时才画。
    let explanation = if judged && view.show_explanation {
        view.question
            .explanation
            .as_deref()
            .map(html_to_text)
            .filter(|text| !text.trim().is_empty())
    } else {
        None
    };
    let verdict_h = u16::from(judged);
    let expl_h = if explanation.is_some() {
        explanation_height(area.height)
    } else {
        0
    };

    let [question_area, verdict_area, expl_area] = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(verdict_h),
        Constraint::Length(expl_h),
    ])
    .areas(area);

    draw_question(frame, question_area, view);
    if verdict_h > 0 {
        draw_verdict(frame, verdict_area, view);
    }
    if expl_h > 0 {
        if let Some(text) = &explanation {
            draw_explanation(frame, expl_area, text);
        }
    }
}

/// 解析面板高度：约占面板区 40%，且题目面板至少留 [`QUESTION_MIN_H`] 行；
/// 挤不出来就返回 0（整块不画，题干与选项优先）。
fn explanation_height(height: u16) -> u16 {
    let room = height.saturating_sub(1); // 先扣判分行
    if room < QUESTION_MIN_H + 4 {
        return 0;
    }
    let want = (u32::from(room) * 5 / 12).clamp(4, 12) as u16;
    let fit = room - QUESTION_MIN_H;
    if fit < 4 {
        return 0;
    }
    want.min(fit)
}

fn draw_question(frame: &mut Frame, area: Rect, view: &AnswerView<'_>) {
    if area.width < 6 || area.height < 3 {
        return;
    }
    let block = panel(Some(Line::from(Span::styled("题目", theme::title()))), true);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 4 || inner.height == 0 {
        return;
    }

    // 题干先按显示宽度自己折行（CJK 占 2 列），这样能算准它占几行，
    // 选项才能紧跟其后、空白留在面板底部（设计稿的排法）。
    let content = inset_row(inner, inner.y, PAD);
    let stem = wrap_display(
        &html_to_text(&view.question.stem),
        usize::from(content.width),
    );
    let flow = question_flow(inner.height, stem.len(), view.question.options.len());

    let mut y = inner.y;
    if flow.badge > 0 {
        draw_meta_row(frame, inset_row(inner, y, PAD), view);
        y += as_u16(flow.badge + flow.gap_after_badge);
    }
    if flow.stem > 0 && content.width > 0 {
        let lines: Vec<Line<'static>> = stem
            .iter()
            .take(flow.stem)
            .map(|text| Line::from(Span::styled(text.clone(), theme::body())))
            .collect();
        frame.render_widget(
            Paragraph::new(lines),
            Rect {
                height: as_u16(flow.stem),
                ..inset_row(inner, y, PAD)
            },
        );
    }
    y += as_u16(flow.stem + flow.gap_before_options);
    if flow.options > 0 {
        draw_options(frame, inner, y, view, flow.options);
    }
}

/// 题目面板内部的垂直分配（行数）：徽标 / 空行 / 题干 / 空行 / 选项。
struct QuestionFlow {
    badge: usize,
    gap_after_badge: usize,
    stem: usize,
    gap_before_options: usize,
    options: usize,
}

/// 从上往下分配：徽标和空行只在宽裕时画，题干至少留 1 行，选项优先于题干展开。
fn question_flow(height: u16, stem_lines: usize, options: usize) -> QuestionFlow {
    let mut remaining = usize::from(height);
    let badge = usize::from(remaining >= 3);
    remaining -= badge;
    let gap_after_badge = usize::from(badge > 0 && remaining >= 3);
    remaining -= gap_after_badge;
    let options_h = options.min(remaining.saturating_sub(1));
    remaining -= options_h;
    let gap_before_options = usize::from(options_h > 0 && remaining >= 2);
    remaining -= gap_before_options;
    QuestionFlow {
        badge,
        gap_after_badge,
        stem: stem_lines.min(remaining),
        gap_before_options,
        options: options_h,
    }
}

/// 面板第一行：题型徽标 + 模块名（+ 含图标记）。
fn draw_meta_row(frame: &mut Frame, area: Rect, view: &AnswerView<'_>) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let (label, badge_style) = badge(view.question.qtype.as_str());
    let mut spans = Vec::with_capacity(5);
    spans.push(Span::styled(format!("[{label}]"), badge_style));
    if !view.question.module.is_empty() {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(view.question.module.clone(), theme::muted()));
    }
    if view.question.has_images() {
        spans.push(Span::styled("  ·  含图", theme::muted()));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

// ============================================================
// 选项
// ============================================================

/// 一个选项在当前状态下要画的东西。
struct OptionRow<'a> {
    key: &'a str,
    text: String,
    /// 作答态：已勾选；判分态：是用户选的
    chosen: bool,
    /// 判分态：是正确答案（作答态恒为 false，避免提前泄题）
    correct: bool,
}

fn option_rows<'a>(question: &'a Question, state: &AnswerState) -> Vec<OptionRow<'a>> {
    let (chosen, judged): (&[String], bool) = match state {
        AnswerState::Asking { selected } => (selected.as_slice(), false),
        AnswerState::Judged { chosen, .. } => (chosen.as_slice(), true),
    };
    question
        .options
        .iter()
        .map(|option| OptionRow {
            key: option.key.as_str(),
            text: html_to_text(&option.text),
            chosen: chosen.iter().any(|key| key == &option.key),
            correct: judged && question.answer.contains(&option.key),
        })
        .collect()
}

fn draw_options(frame: &mut Frame, inner: Rect, top: u16, view: &AnswerView<'_>, max_rows: usize) {
    let judged = matches!(view.state, AnswerState::Judged { .. });
    let rows = option_rows(view.question, view.state);
    if rows.is_empty() {
        return;
    }

    // 判分态的行尾标记：正确 → 正确答案，选了但错 → 你选的。
    let mut tags: Vec<Option<(&'static str, Style)>> = rows
        .iter()
        .map(|row| {
            if !judged {
                return None;
            }
            match (row.correct, row.chosen) {
                (true, true) => Some(("正确答案 · 你选的", theme::ok())),
                (true, false) => Some(("正确答案", theme::ok())),
                (false, true) => Some(("你选的", theme::bad())),
                (false, false) => None,
            }
        })
        .collect();
    let mut tag_w = tags
        .iter()
        .flatten()
        .map(|(text, _)| as_u16(ui::display_width(text)))
        .max()
        .unwrap_or(0);
    // 太窄就不标：✓ / ✗ 已经把对错说清楚了。
    if inner.width < tag_w + TAG_GAP + TEXT_MIN_W {
        tag_w = 0;
        tags.fill(None);
    }
    let text_w = inner
        .width
        .saturating_sub(tag_w + if tag_w > 0 { TAG_GAP } else { 0 });

    for (index, row) in rows.iter().enumerate() {
        if index >= max_rows {
            break;
        }
        let y = top + as_u16(index);
        if y >= inner.bottom() {
            break;
        }
        draw_option_row(frame, inner, y, row, judged, tags[index], text_w);
    }
}

fn draw_option_row(
    frame: &mut Frame,
    inner: Rect,
    y: u16,
    row: &OptionRow<'_>,
    judged: bool,
    tag: Option<(&'static str, Style)>,
    text_w: u16,
) {
    if inner.width == 0 || y >= inner.bottom() {
        return;
    }
    let row_area = Rect {
        x: inner.x,
        y,
        width: inner.width,
        height: 1,
    };

    if !judged && row.chosen {
        // 整行铺聚焦色底：先铺满（含行尾空白），再把文字压在上面。
        let blank = " ".repeat(usize::from(inner.width));
        frame.render_widget(
            Paragraph::new(Span::styled(blank, theme::cursor_row())),
            row_area,
        );
    }

    let spans = if judged {
        judged_spans(row)
    } else {
        asking_spans(row)
    };
    frame.render_widget(
        Paragraph::new(Line::from(spans)),
        Rect {
            width: text_w.min(inner.width),
            ..row_area
        },
    );

    if let Some((text, style)) = tag {
        let tag_w = as_u16(ui::display_width(text)).min(inner.right() - inner.x);
        if tag_w > 0 {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(text, style)).alignment(Alignment::Right)),
                Rect {
                    x: inner.right() - tag_w,
                    y,
                    width: tag_w,
                    height: 1,
                },
            );
        }
    }
}

/// 作答态：`▌ A  文本`（选中的整行交给 [`theme::cursor_row`]）。
fn asking_spans(row: &OptionRow<'_>) -> Vec<Span<'static>> {
    if row.chosen {
        vec![
            Span::styled("▌ ", theme::cursor_row()),
            Span::styled(row.key.to_string(), theme::cursor_row()),
            Span::styled("  ", theme::cursor_row()),
            Span::styled(row.text.clone(), theme::cursor_row()),
        ]
    } else {
        vec![
            Span::raw("  "),
            Span::styled(row.key.to_string(), theme::key()),
            Span::raw("  "),
            Span::styled(row.text.clone(), theme::body()),
        ]
    }
}

/// 判分态：`✓ D  文本` / `✗ B  文本` / `  C  文本`（未涉及的行整体弱化）。
fn judged_spans(row: &OptionRow<'_>) -> Vec<Span<'static>> {
    let (prefix, prefix_style, row_style) = if row.correct {
        ("✓ ", theme::ok(), theme::body())
    } else if row.chosen {
        ("✗ ", theme::bad(), theme::body())
    } else {
        ("  ", theme::muted(), theme::muted())
    };
    vec![
        Span::styled(prefix, prefix_style),
        Span::styled(row.key.to_string(), row_style),
        Span::raw("  "),
        Span::styled(row.text.clone(), row_style),
    ]
}

// ============================================================
// 判分行 / 解析面板
// ============================================================

fn draw_verdict(frame: &mut Frame, area: Rect, view: &AnswerView<'_>) {
    let AnswerState::Judged {
        correct,
        elapsed_ms,
        ..
    } = view.state
    else {
        return;
    };
    if area.width == 0 || area.height == 0 {
        return;
    }
    // 设计稿里是一条深色 pill：整行铺面板底色，再压一行字。
    let fill = " ".repeat(usize::from(area.width));
    frame.render_widget(Paragraph::new(Span::styled(fill, theme::panel_bg())), area);

    let mut spans = vec![Span::raw("  ")];
    if *correct {
        spans.push(Span::styled("✓ 正确", theme::ok()));
    } else {
        spans.push(Span::styled("✗ 错误", theme::bad()));
        spans.push(Span::styled(" · 正确答案 ", theme::muted()));
        spans.push(Span::styled(answer_keys(view.question), theme::ok()));
    }
    spans.push(Span::styled(" · 用时 ", theme::muted()));
    spans.push(Span::styled(
        format!("{} 秒", secs_of(*elapsed_ms)),
        theme::number(),
    ));
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_explanation(frame: &mut Frame, area: Rect, text: &str) {
    if area.width < 6 || area.height < 3 {
        return;
    }
    let block = panel(
        Some(Line::from(Span::styled("解析", theme::title()))),
        false,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 4 || inner.height == 0 {
        return;
    }
    let content = Rect {
        x: inner.x + PAD,
        width: inner.width.saturating_sub(PAD * 2),
        ..inner
    };
    if content.width == 0 {
        return;
    }
    // 不做滚动：超出面板的部分直接裁掉。
    frame.render_widget(
        Paragraph::new(text)
            .style(theme::body())
            .wrap(Wrap { trim: true }),
        content,
    );
}

// ============================================================
// 底栏
// ============================================================

fn draw_hints(frame: &mut Frame, area: Rect, view: &AnswerView<'_>) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let judged = matches!(view.state, AnswerState::Judged { .. });
    let (favorite_key, favorite_label, favorite_style) = if view.favorite {
        ("f", "已收藏", theme::ok())
    } else {
        ("f", "收藏", theme::muted())
    };

    let mut parts: Vec<(&str, &str, Style)> = Vec::with_capacity(7);
    if judged && view.grade_prompt {
        // 复习：反馈定稿才落库，所以这里给的是档位，不是「下一题」
        parts.push(("a", "重来", theme::bad()));
        parts.push(("h", "困难", theme::warn()));
        parts.push(("g", "良好", theme::ok()));
        parts.push(("e", "简单", theme::title()));
        parts.push(("↵", "建议", theme::muted()));
    } else if judged {
        parts.push(("↵", "下一题", theme::muted()));
    } else {
        parts.push(("A-D", "选择", theme::muted()));
        parts.push(("↵", "提交", theme::muted()));
        parts.push(("s", "跳过", theme::muted()));
    }
    parts.push((favorite_key, favorite_label, favorite_style));
    parts.push(("q", "退出", theme::muted()));

    let mut spans = Vec::with_capacity(parts.len() * 4);
    for (index, (key, desc, desc_style)) in parts.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" · ", theme::muted()));
        }
        spans.push(Span::styled(*key, theme::key()));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(*desc, *desc_style));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_status(frame: &mut Frame, area: Rect, view: &AnswerView<'_>) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let lamp_w = as_u16(ui::display_width(LAMP)).min(area.width);
    let [left, right] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(lamp_w)]).areas(area);
    if !view.status.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled(view.status.to_string(), theme::muted())),
            left,
        );
    }
    frame.render_widget(Paragraph::new(lamp_line()), right);
}

/// 底栏右端的在线灯。
const LAMP: &str = "● 在线";

fn lamp_line() -> Line<'static> {
    Line::from(vec![
        Span::styled("●", theme::ok()),
        Span::raw(" "),
        Span::styled("在线", theme::muted()),
    ])
}

// ============================================================
// 小结卡内容
// ============================================================

fn summary_lines(view: &SummaryView<'_>) -> Vec<Line<'static>> {
    let ratio = if view.answered > 0 {
        view.correct as f64 / view.answered as f64
    } else {
        0.0
    };
    let (filled, empty) = bar_split(ratio, 5);
    vec![
        Line::from(Span::styled(view.title.to_string(), theme::title())),
        Line::from(""),
        Line::from(vec![
            Span::styled("题量 ", theme::muted()),
            Span::styled(view.total.to_string(), theme::number()),
            Span::styled(" · 答 ", theme::muted()),
            Span::styled(view.answered.to_string(), theme::number()),
            Span::styled(" · 对 ", theme::muted()),
            Span::styled(view.correct.to_string(), theme::number()),
        ]),
        Line::from(vec![
            Span::styled("正确率 ", theme::muted()),
            Span::styled("▰".repeat(filled), theme::bar()),
            Span::styled("▱".repeat(empty), theme::muted()),
            Span::raw(" "),
            Span::styled(format!("{:.1}%", ratio * 100.0), theme::title()),
        ]),
        Line::from(vec![
            Span::styled("用时 ", theme::muted()),
            Span::styled(mmss(view.elapsed.as_secs()), theme::number()),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled("↵", theme::key()),
            Span::raw(" "),
            Span::styled("返回", theme::muted()),
        ]),
    ]
}

// ============================================================
// 小工具
// ============================================================

/// 圆角面板，标题嵌在框顶（左右各留一格）；`None` 表示不带标题。
fn panel(title: Option<Line<'static>>, focused: bool) -> Block<'static> {
    let border = if focused {
        theme::border_focus()
    } else {
        theme::border()
    };
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(border)
        .style(theme::panel_bg());
    if let Some(title) = title {
        let mut spans = vec![Span::raw(" ")];
        spans.extend(title.spans);
        spans.push(Span::raw(" "));
        block = block.title(Line::from(spans));
    }
    block
}

/// 面板内的一行内容区：左右各留 `pad` 列。
fn inset_row(inner: Rect, y: u16, pad: u16) -> Rect {
    Rect {
        x: inner.x + pad.min(inner.width),
        y,
        width: inner.width.saturating_sub(pad.saturating_mul(2)),
        height: 1,
    }
}

/// 题型徽标：字与色都按 qtype 换（单选 / 多选 / 判断）。
fn badge(qtype: &str) -> (&'static str, Style) {
    match qtype {
        "multiple" => ("多选", theme::number()),
        "judge" => ("判断", theme::key()),
        _ => ("单选", theme::title()),
    }
}

/// 正确答案的 key（多选按 `A/C` 摆一行）。
fn answer_keys(question: &Question) -> String {
    if question.answer.is_empty() {
        "—".to_string()
    } else {
        question.answer.join("/")
    }
}

/// 本屏进度：`index / total`，越界自动夹住。
fn ratio_of(index: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        index.min(total) as f64 / total as f64
    }
}

/// 比例 → （填充格数，空格数）。
fn bar_split(ratio: f64, width: usize) -> (usize, usize) {
    let width = width.max(1);
    let filled = (ratio.clamp(0.0, 1.0) * width as f64).round() as usize;
    let filled = filled.min(width);
    (filled, width - filled)
}

/// 一行 span 的显示宽度（CJK 按 2 列算）。
fn line_width(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|span| ui::display_width(&span.content))
        .sum()
}

/// 按显示宽度硬折行（CJK 每字 2 列）：折出来的每行都装得下，题干占几行就能算准。
///
/// 题干以中文为主，空格很少；必要时会在词中间断开，好过让 Paragraph 再折一次
/// 把选项挤下去。
fn wrap_display(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        if ch == '\n' {
            lines.push(std::mem::take(&mut current));
            used = 0;
            continue;
        }
        let mut buf = [0u8; 4];
        let cells = ui::display_width(ch.encode_utf8(&mut buf));
        if used + cells > width && used > 0 {
            lines.push(std::mem::take(&mut current));
            used = 0;
        }
        current.push(ch);
        used += cells;
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

/// usize → u16：溢出按上限夹住（绘制尺寸都远小于 65535）。
fn as_u16(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

/// 毫秒 → 秒（向上取整，判分行不出现「0 秒」）。
fn secs_of(ms: u64) -> u64 {
    ms.div_ceil(1000)
}

/// 秒 → `mm:ss`（超过 60 分钟继续按分钟累计）。
fn mmss(seconds: u64) -> String {
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

#[cfg(test)]
mod tests {
    use ratatui::backend::TestBackend;
    use ratatui::buffer::{Buffer, Cell};
    use ratatui::Terminal;

    use super::*;

    fn option(key: &str, text: &str) -> shuati_core::model::QuestionOption {
        shuati_core::model::QuestionOption {
            key: key.to_string(),
            text: text.to_string(),
        }
    }

    /// 一道像真题的单选：四个选项 + 解析（题干与解析都带 HTML）。
    fn sample_question() -> Question {
        Question {
            id: None,
            module: "常识判断".into(),
            qtype: "single".into(),
            stem: "<p>下列不属于夫妻共同财产的是：</p>".into(),
            options: vec![
                option("A", "婚前房屋在婚后所得的租金"),
                option("B", "夫妻关系存续期间，军人的复员费和自主择业费"),
                option("C", "赠与合同中确定只归一方的财产"),
                option(
                    "D",
                    "婚姻关系存续期间虽未实际取得，但明确可以取得的财产性收益",
                ),
            ],
            answer: vec!["D".to_string()],
            explanation: Some(
                "<p>A 项租金属于婚后经营性收入；B 项复员费按婚姻存续年限折算为共同财产；\
                 C 项赠与合同确定只归一方的，属个人财产。D 项为本题正确选项。</p>"
                    .to_string(),
            ),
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

    fn sample_view<'a>(question: &'a Question, state: &'a AnswerState) -> AnswerView<'a> {
        AnswerView {
            title: "练习 · 常识判断",
            index: 3,
            total: 10,
            elapsed_total: Duration::from_secs(133),
            question,
            state,
            favorite: false,
            grade_prompt: false,
            show_explanation: true,
            status: "已记录 · SM-2 下次 明天",
        }
    }

    /// 渲一帧，同时给出「逐行文本」和原始缓冲（断言底色要用后者）。
    fn render_frame(
        width: u16,
        height: u16,
        draw_fn: impl FnOnce(&mut Frame),
    ) -> (Vec<String>, Buffer) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("测试终端");
        terminal.draw(draw_fn).expect("答题屏应能渲染一帧");
        let buffer = terminal.backend().buffer().clone();
        let rows = buffer
            .content()
            .chunks(usize::from(width))
            .map(row_text)
            .collect();
        (rows, buffer)
    }

    /// 一行 cell → 文本。
    ///
    /// `TestBackend` 里一个 CJK 字符占两格：第一格是字形，第二格被 reset 成空格。
    /// 直接拼 `symbol` 会得到「婚 前」这种带空格的串，所以宽字形的续格要跳过
    /// （与 `home.rs` 测试里的同名辅助一致）。
    fn row_text(cells: &[Cell]) -> String {
        let mut text = String::new();
        let mut skip = false;
        for cell in cells {
            if skip {
                skip = false;
                continue;
            }
            let symbol = cell.symbol();
            text.push_str(symbol);
            if ui::display_width(symbol) >= 2 {
                skip = true;
            }
        }
        text
    }

    fn row_of(rows: &[String], needle: &str) -> usize {
        rows.iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("找不到含「{needle}」的行：\n{}", rows.join("\n")))
    }

    fn row_cells(buffer: &Buffer, width: u16, y: usize) -> &[Cell] {
        let start = y * usize::from(width);
        &buffer.content()[start..start + usize::from(width)]
    }

    #[test]
    fn asking_screen_shows_stem_options_and_hinted_keys() {
        let question = sample_question();
        let state = AnswerState::Asking {
            selected: vec!["B".to_string()],
        };
        let view = sample_view(&question, &state);
        let (rows, buffer) = render_frame(100, 30, |frame| draw(frame, frame.area(), &view));
        let screen = rows.join("\n");

        assert!(
            screen.contains("下列不属于夫妻共同财产的是"),
            "缺题干文字：\n{screen}"
        );
        // 四个选项的 key 与正文都要在屏上（选中行前面多一个高亮条，不影响 substring）。
        for (key, text) in [
            ("A", "婚前房屋在婚后所得的租金"),
            ("B", "夫妻关系存续期间，军人的复员费和自主择业费"),
            ("C", "赠与合同中确定只归一方的财产"),
            (
                "D",
                "婚姻关系存续期间虽未实际取得，但明确可以取得的财产性收益",
            ),
        ] {
            assert!(
                screen.contains(&format!("{key}  {text}")),
                "选项 {key} 缺 key 或正文：\n{screen}"
            );
        }
        assert!(screen.contains("↵ 提交"), "底栏缺提交键位：\n{screen}");
        assert!(screen.contains("▌"), "选中行缺行首高亮条：\n{screen}");

        // 选中行整行铺聚焦色底：至少 20 格（100 列宽下整行内宽是 98）。
        let y = row_of(&rows, "夫妻关系存续期间");
        let focus = theme::palette().border_focus;
        let filled = row_cells(&buffer, 100, y)
            .iter()
            .filter(|cell| cell.bg == focus)
            .count();
        assert!(
            filled >= 20,
            "选中行应整行铺聚焦色底，实际只有 {filled} 格：\n{screen}"
        );
    }

    #[test]
    fn judged_screen_shows_verdict_marks_and_explanation() {
        let question = sample_question();
        let state = AnswerState::Judged {
            chosen: vec!["B".to_string()],
            correct: false,
            elapsed_ms: 12_000,
        };
        let view = sample_view(&question, &state);
        let (rows, _) = render_frame(100, 30, |frame| draw(frame, frame.area(), &view));
        let screen = rows.join("\n");

        assert!(screen.contains('✓'), "缺答对标记：\n{screen}");
        assert!(screen.contains('✗'), "缺答错标记：\n{screen}");
        assert!(
            screen.contains("正确答案"),
            "选项行尾缺「正确答案」：\n{screen}"
        );
        assert!(
            screen.contains("你选的"),
            "选项行尾缺「你选的」：\n{screen}"
        );
        assert!(
            screen.contains("A 项租金属于婚后经营性收入"),
            "解析面板缺正文首句：\n{screen}"
        );
        assert!(screen.contains("12 秒"), "判分行缺本题用时：\n{screen}");
    }

    #[test]
    fn summary_card_shows_counts_rate_and_time() {
        let summary = SummaryView {
            title: "练习 · 常识判断",
            total: 6,
            answered: 6,
            correct: 4,
            elapsed: Duration::from_secs(128),
        };
        let (rows, _) = render_frame(100, 30, |frame| draw_summary(frame, frame.area(), &summary));
        let screen = rows.join("\n");

        assert!(
            screen.contains("题量 6 · 答 6 · 对 4"),
            "小结缺题量 / 对错：\n{screen}"
        );
        assert!(
            screen.contains("正确率 ▰▰▰▱▱ 66.7%"),
            "小结缺正确率与条形：\n{screen}"
        );
        assert!(screen.contains("用时 02:08"), "小结缺用时：\n{screen}");
        assert!(screen.contains("↵ 返回"), "小结缺返回键位：\n{screen}");
    }

    #[test]
    fn small_terminals_render_without_overflow() {
        let question = sample_question();
        for (width, height) in [(80u16, 24u16), (60, 20)] {
            for state in [
                AnswerState::Asking {
                    selected: vec!["A".to_string()],
                },
                AnswerState::Judged {
                    chosen: vec!["D".to_string()],
                    correct: true,
                    elapsed_ms: 21_000,
                },
            ] {
                let view = sample_view(&question, &state);
                let (rows, _) =
                    render_frame(width, height, |frame| draw(frame, frame.area(), &view));
                assert_eq!(rows.len(), usize::from(height), "{width}×{height} 行数不对");
                let screen = rows.join("\n");
                assert!(
                    screen.contains("下列不属于夫妻共同财产的是"),
                    "{width}×{height} 缺题干：\n{screen}"
                );
                assert!(
                    screen.contains("婚前房屋在婚后所得的租金"),
                    "{width}×{height} 缺选项：\n{screen}"
                );
                assert!(
                    screen.contains("↵ 提交") || screen.contains("↵ 下一题"),
                    "{width}×{height} 缺底栏键位：\n{screen}"
                );
            }

            let summary = SummaryView {
                title: "练习",
                total: 3,
                answered: 3,
                correct: 1,
                elapsed: Duration::from_secs(9),
            };
            let (rows, _) = render_frame(width, height, |frame| {
                draw_summary(frame, frame.area(), &summary)
            });
            assert_eq!(rows.len(), usize::from(height));
        }
    }

    #[test]
    fn long_stem_is_clipped_but_the_options_stay_visible() {
        let mut question = sample_question();
        question.stem = format!("<p>{}</p>", "很长的题干句子，".repeat(40));
        let state = AnswerState::Asking {
            selected: Vec::new(),
        };
        let view = sample_view(&question, &state);
        let (rows, _) = render_frame(80, 24, |frame| draw(frame, frame.area(), &view));
        let screen = rows.join("\n");
        assert!(
            screen.contains("婚前房屋在婚后所得的租金"),
            "题干再长也得先保住选项：\n{screen}"
        );
        assert_eq!(rows.len(), 24, "不该画到屏幕外面");
    }

    #[test]
    fn stem_wrapping_respects_the_display_width() {
        let lines = wrap_display("下列不属于夫妻共同财产的是：", 12);
        assert!(lines.len() > 1, "12 列装不下 14 个汉字");
        for line in &lines {
            assert!(
                ui::display_width(line) <= 12,
                "折行超宽：{line:?} 占 {} 列",
                ui::display_width(line)
            );
        }
        assert_eq!(lines.concat(), "下列不属于夫妻共同财产的是：");
        assert_eq!(wrap_display("", 12), vec![String::new()]);
        assert_eq!(
            wrap_display("短", 0),
            vec!["短".to_string()],
            "宽度 0 也不能死循环"
        );
    }

    #[test]
    fn favorite_marks_the_title_and_flips_the_hint() {
        let question = sample_question();
        let state = AnswerState::Asking {
            selected: Vec::new(),
        };
        let mut view = sample_view(&question, &state);
        view.favorite = true;
        let (rows, _) = render_frame(100, 30, |frame| draw(frame, frame.area(), &view));
        let screen = rows.join("\n");

        assert!(screen.contains('★'), "收藏态缺标题行星标：\n{screen}");
        assert!(
            screen.contains("f 已收藏"),
            "收藏态键位提示没翻转：\n{screen}"
        );
        assert!(
            !screen.contains("f 收藏"),
            "收藏态不该再出现未收藏提示：\n{screen}"
        );
    }
}
