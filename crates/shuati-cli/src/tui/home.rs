//! 首页屏：头部键值区 + 左「模块」表格 + 右「本周 / 继续」+ 底栏。
//!
//! 布局与配色对齐 `docs/research/mockup/01-home.png`（120×34 字符网格），
//! 80×24 起自适应：右栏变窄时「本周」七日自动折成两行，再窄就只画左栏。
//!
//! 这里只做**只读**展示：`j/k` 只移动高亮，不触发任何动作。

use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Cell, Clear, HighlightSpacing, Paragraph, Row, Table, TableState,
};
use ratatui::Frame;

use crate::stats::{DayCount, HomeData, ModuleStat, ResumeInfo};
use crate::ui;

use super::theme;

/// 状态灯 / 底栏状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// 数据新鲜，可交互
    Online,
    /// 正在重新取数
    Refreshing,
    /// 上次取数失败（错误文本，不退出界面）
    Error(String),
}

/// 首页状态。
#[derive(Debug, Clone)]
pub struct Home {
    /// 上次成功取到的数据
    pub data: HomeData,
    /// 模块表格的选中行（0 起）
    pub selected: usize,
    /// 状态灯
    pub status: Status,
    /// 上次成功取数的本地时间（`HH:MM`）
    pub synced_at: String,
    /// 是否需要重绘（只在脏的时候 draw）
    pub dirty: bool,
    /// 是否正在显示帮助弹层
    pub show_help: bool,
}

impl Home {
    /// 用刚取到的数据建立首页。
    pub fn new(data: HomeData) -> Self {
        Self::with_synced_at(data, local_hhmm())
    }

    /// 用指定同步时间建立首页（测试用，避免依赖墙钟）。
    pub fn with_synced_at(data: HomeData, synced_at: String) -> Self {
        let mut home = Self {
            data,
            selected: 0,
            status: Status::Online,
            synced_at,
            dirty: true,
            show_help: false,
        };
        home.clamp_selection();
        home
    }

    /// 刷新成功：换数据、更新同步时间、状态灯回到在线。
    pub fn apply_refresh(&mut self, data: HomeData) {
        self.data = data;
        self.synced_at = local_hhmm();
        self.status = Status::Online;
        self.clamp_selection();
        self.dirty = true;
    }

    /// 刷新失败：只把错误写进状态行，界面不退出、旧数据保留。
    pub fn apply_error(&mut self, message: String) {
        self.status = Status::Error(message);
        self.dirty = true;
    }

    /// 移动模块选中行（`delta` 为 ±1），到头即停。
    pub fn move_selection(&mut self, delta: isize) {
        if self.data.modules.is_empty() {
            return;
        }
        let last = self.data.modules.len() - 1;
        let next = self.selected.saturating_add_signed(delta).min(last);
        if next != self.selected {
            self.selected = next;
            self.dirty = true;
        }
    }

    /// `?` 打开 / 关闭帮助弹层。
    pub fn toggle_help(&mut self) {
        self.show_help = !self.show_help;
        self.dirty = true;
    }

    /// 数据变化后把选中行夹回合法范围。
    pub fn clamp_selection(&mut self) {
        let last = self.data.modules.len().saturating_sub(1);
        self.selected = self.selected.min(last);
    }
}

/// 本地时间 `HH:MM`。
pub fn local_hhmm() -> String {
    chrono::Local::now().format("%H:%M").to_string()
}

/// 画一屏首页。调用方负责在 `dirty` 时调用。
pub fn draw(frame: &mut Frame, app: &Home) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    // 整屏底色（设计稿 #15161c，不是终端默认黑）
    frame.render_widget(Block::default().style(theme::page_bg()), area);

    let [title_row, _, header, _, body, hint_row, status_row] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(5),
        Constraint::Length(if area.height >= 28 { 1 } else { 0 }),
        Constraint::Min(4),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);

    draw_title(frame, title_row, app);
    draw_header(frame, header, app);
    draw_body(frame, body, app);
    draw_hint(frame, hint_row);
    draw_status(frame, status_row, app);
    if app.show_help {
        draw_help(frame, area);
    }
}

// ============================================================
// 标题栏
// ============================================================

fn draw_title(frame: &mut Frame, area: Rect, app: &Home) {
    let left = Line::from(Span::styled("刷题 · 考编", theme::title()));
    let right = Line::from(vec![
        num(app.data.module_count as i64),
        Span::styled(" 模块 · 连续 ", theme::muted()),
        num(app.data.streak),
        Span::styled(" 天", theme::muted()),
    ])
    .alignment(Alignment::Right);
    frame.render_widget(Paragraph::new(left), area);
    frame.render_widget(Paragraph::new(right), area);
}

// ============================================================
// 头部：5 行键值 + 右侧 3 列上下文快捷键
// ============================================================

fn draw_header(frame: &mut Frame, area: Rect, app: &Home) {
    let show_hints = area.width >= 76;
    let [kv_area, hint_area] = if show_hints {
        Layout::horizontal([Constraint::Min(40), Constraint::Length(34)]).areas(area)
    } else {
        [area, Rect::new(0, 0, 0, 0)]
    };
    frame.render_widget(Paragraph::new(kv_text(app)), kv_area);
    if show_hints {
        frame.render_widget(Paragraph::new(hint_text()), hint_area);
    }
}

fn kv_text(app: &Home) -> Text<'static> {
    let data = &app.data;
    let today_pct = data.today_pct().round() as i64;
    Text::from(vec![
        kv_line(
            "今日",
            vec![
                num(data.today_answered),
                body(" 题 · "),
                num(today_pct),
                body("% 正确"),
            ],
        ),
        kv_line(
            "待复习",
            vec![
                num(data.due),
                body(" 到期 · "),
                num(data.overdue),
                body(" 逾期"),
            ],
        ),
        kv_line("错题本", vec![num(data.wrong_total), body(" 题")]),
        kv_line(
            "题库",
            vec![
                num(data.bank_total),
                body(" 题 · "),
                num(data.module_count as i64),
                body(" 模块"),
            ],
        ),
        kv_line("连续", vec![num(data.streak), body(" 天")]),
    ])
}

/// 一行键值：键占 10 列（CJK 按显示宽度），再空 2 列接值。
fn kv_line(key: &str, value: Vec<Span<'static>>) -> Line<'static> {
    let mut spans = vec![
        Span::styled(ui::pad_display(key, 10), theme::muted()),
        Span::raw("  "),
    ];
    spans.extend(value);
    Line::from(spans)
}

/// 头部右侧的上下文快捷键：3 列 × 3 行（键占 5 列 + 说明）。
fn hint_text() -> Text<'static> {
    // 只列**当前真的能按**的键：S2 起 `:` / `p` / `n` / `w` 都接上了。
    const COLUMNS: [[(&str, &str); 3]; 3] = [
        [(":", "命令"), ("↵", "开练"), ("p", "套卷")],
        [("n", "笔记"), ("w", "错题"), ("r", "刷新")],
        [("j/k", "移动"), ("?", "帮助"), ("q", "退出")],
    ];
    let lines: Vec<Line<'static>> = COLUMNS
        .iter()
        .map(|row| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            let mut first = true;
            for (key, desc) in row {
                if key.is_empty() {
                    continue;
                }
                if !first {
                    spans.push(Span::raw("  "));
                }
                first = false;
                spans.push(Span::styled(ui::pad_display(key, 5), theme::key()));
                spans.push(Span::raw(" "));
                spans.push(Span::styled(*desc, theme::muted()));
            }
            Line::from(spans)
        })
        .collect();
    Text::from(lines)
}

// ============================================================
// 主体：左「模块」表格 / 右「本周 + 继续」
// ============================================================

fn draw_body(frame: &mut Frame, area: Rect, app: &Home) {
    // 80 列：左 40 右 39（含 1 列间隔）。再窄就只保留左栏，不硬挤成两列。
    if area.width < 72 {
        draw_modules(frame, area, app);
        return;
    }
    let left_w = (u32::from(area.width) * 46 / 100) as u16;
    let left_w = left_w.clamp(40, area.width - 30);
    let right_w = area.width.saturating_sub(left_w + 1).max(1);
    let [left, _, right] = Layout::horizontal([
        Constraint::Length(left_w),
        Constraint::Length(1),
        Constraint::Length(right_w),
    ])
    .areas(area);
    draw_modules(frame, left, app);
    draw_side(frame, right, app);
}

fn draw_modules(frame: &mut Frame, area: Rect, app: &Home) {
    if area.width < 6 || area.height < 3 {
        return;
    }
    let title = Line::from(vec![
        Span::styled("模块 ", theme::title()),
        Span::styled("[", theme::muted()),
        num(app.data.modules.len() as i64),
        Span::styled("]", theme::muted()),
    ]);
    let block = panel(title, true);
    let inner = block.inner(area);
    // 选中符号 2 列 + 模块名 14 + 题量 6 + 正确率 6 + 3 个 2 列间隔 = 34
    let bar_w = inner.width.saturating_sub(34).clamp(3, 10);
    let widths = [
        Constraint::Length(14),
        Constraint::Length(6),
        Constraint::Length(6),
        Constraint::Length(bar_w),
    ];
    let header = Row::new(vec![
        Cell::from("模块"),
        right_cell("题量"),
        right_cell("正确率"),
        Cell::from(if bar_w >= 6 { "进度条" } else { "进度" }),
    ])
    .style(theme::header_row());

    // 首页按题量从多到少排（设计稿顺序；`stats` 的原始顺序是模块名字典序）。
    let modules = sorted_modules(&app.data);
    let rows: Vec<Row<'static>> = modules
        .iter()
        .enumerate()
        .map(|(index, module)| module_row(module, index == app.selected, bar_w as usize))
        .collect();

    let table = Table::new(rows, widths)
        .header(header)
        .block(block)
        .column_spacing(2)
        .row_highlight_style(theme::cursor_row())
        .highlight_symbol(Text::from("▌ "))
        .highlight_spacing(HighlightSpacing::Always);

    let mut state = TableState::default();
    if !modules.is_empty() {
        state.select(Some(app.selected.min(modules.len() - 1)));
    }
    frame.render_stateful_widget(table, area, &mut state);
}

/// 模块按题量从多到少排；题量并列时按模块名，保证每次刷新顺序稳定。
fn sorted_modules(data: &HomeData) -> Vec<&ModuleStat> {
    let mut modules: Vec<&ModuleStat> = data.modules.iter().collect();
    modules.sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.module.cmp(&b.module)));
    modules
}

fn module_row(module: &ModuleStat, selected: bool, bar_w: usize) -> Row<'static> {
    let pct = ui::pct(module.correct, module.answered);
    let name = module.module.clone();
    let total = thousands(module.total);
    let percent = format!("{pct:.0}%");
    if selected {
        // 选中行不上任何前景色：整行由 row_highlight_style 覆盖成深色字 + 聚焦色底。
        Row::new(vec![
            Cell::from(name),
            Cell::from(right_line(plain_span(total))),
            Cell::from(right_line(plain_span(percent))),
            Cell::from(plain_bar(pct, bar_w)),
        ])
    } else {
        Row::new(vec![
            Cell::from(Span::styled(name, theme::body())),
            Cell::from(right_line(num_span_str(total))),
            Cell::from(right_line(num_span_str(percent))),
            Cell::from(progress_bar(pct, bar_w)),
        ])
    }
}

fn draw_side(frame: &mut Frame, area: Rect, app: &Home) {
    if area.width < 12 || area.height < 3 {
        return;
    }
    // 右栏内宽 = 面板宽 - 边框 2 - 左右内边距 2
    let content_w = area.width.saturating_sub(4);
    let days = day_lines(app, content_w);
    // 面板高 = 边框 2 + 顶部留白 1 + 日行 + 趋势 1 + 汇总 1
    let week_h = (2 + 1 + days.len() as u16 + 2).min(area.height);
    let [week_area, rest] =
        Layout::vertical([Constraint::Length(week_h), Constraint::Min(0)]).areas(area);
    draw_week(frame, week_area, days, app);
    if rest.height >= 4 {
        let continue_area = Rect {
            y: rest.y + 1,
            height: rest.height - 1,
            ..rest
        };
        draw_continue(frame, continue_area, app);
    }
}

fn draw_week(frame: &mut Frame, area: Rect, weeks: Vec<Line<'static>>, app: &Home) {
    if area.width < 6 || area.height < 3 {
        return;
    }
    let block = panel(Line::from(Span::styled("本周", theme::title())), false);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 4 || inner.height == 0 {
        return;
    }
    let content = Rect {
        x: inner.x + 1,
        width: inner.width.saturating_sub(2),
        ..inner
    };
    let day_rows = weeks.len() as u16;
    let top = if inner.height > day_rows + 2 {
        inner.y + 1
    } else {
        inner.y
    };
    let mut y = top;
    for line in weeks {
        if y >= inner.bottom() {
            return;
        }
        frame.render_widget(
            Paragraph::new(line),
            Rect {
                y,
                height: 1,
                ..content
            },
        );
        y += 1;
    }
    if y < inner.bottom() {
        frame.render_widget(
            Paragraph::new(trend_line(app, content.width)),
            Rect {
                y,
                height: 1,
                ..content
            },
        );
        y += 1;
    }
    if y < inner.bottom() {
        frame.render_widget(
            Paragraph::new(week_summary(app)),
            Rect {
                y,
                height: 1,
                ..content
            },
        );
    }
}

fn draw_continue(frame: &mut Frame, area: Rect, app: &Home) {
    if area.width < 8 || area.height < 3 {
        return;
    }
    let block = panel(Line::from(Span::styled("继续", theme::title())), false);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 4 || inner.height == 0 {
        return;
    }
    let content = Rect {
        x: inner.x + 1,
        width: inner.width.saturating_sub(2),
        ..inner
    };
    match &app.data.resume {
        Some(resume) => {
            frame.render_widget(
                Paragraph::new(continue_line(resume)),
                Rect {
                    y: content.y,
                    height: 1,
                    ..content
                },
            );

        }
        None => {
            let empty = Line::from(Span::styled("没有正在进行的套卷", theme::muted()));
            frame.render_widget(
                Paragraph::new(empty),
                Rect {
                    y: content.y,
                    height: 1,
                    ..content
                },
            );
        }
    }
}

fn continue_line(resume: &ResumeInfo) -> Line<'static> {
    Line::from(vec![
        Span::styled(resume.title.clone(), theme::title()),
        Span::raw(" "),
        num(resume.total),
        Span::styled(" 题 · 第 ", theme::body()),
        num(resume.cursor),
        Span::styled("/", theme::muted()),
        num(resume.total),
        Span::styled(" · 已用 ", theme::body()),
        num_span_str(mmss(resume.elapsed_secs)),
    ])
}

// ============================================================
// 帮助弹层
// ============================================================

/// `?` 打开的居中帮助：只列本屏真的能按的键。
fn draw_help(frame: &mut Frame, area: Rect) {
    const LINES: [(&str, &str); 6] = [
        ("q", "退出全屏界面"),
        ("r", "重新取数（失败只写状态行）"),
        ("j / k", "上下移动模块高亮"),
        ("?", "打开 / 关闭本帮助"),
        ("esc", "关闭本帮助"),
        ("ctrl-c", "退出（等同 q）"),
    ];
    if area.width < 24 || area.height < 8 {
        return;
    }
    let width = area.width.saturating_sub(4).clamp(24, 48);
    let height = (LINES.len() as u16 + 4).min(area.height);
    let popup = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, popup);
    let block = panel(Line::from(Span::styled("帮助", theme::title())), true);
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.height == 0 || inner.width < 6 {
        return;
    }
    let lines: Vec<Line<'static>> = LINES
        .iter()
        .map(|(key, desc)| {
            Line::from(vec![
                Span::styled(ui::pad_display(key, 8), theme::key()),
                Span::styled(*desc, theme::muted()),
            ])
        })
        .collect();
    let text_area = Rect {
        x: inner.x + 2,
        width: inner.width.saturating_sub(4),
        ..inner
    };
    frame.render_widget(Paragraph::new(Text::from(lines)), text_area);
}

// ============================================================
// 本周：七日题量 + 趋势 + 汇总
// ============================================================

fn day_lines(app: &Home, width: u16) -> Vec<Line<'static>> {
    let days = &app.data.week_days;
    if days.is_empty() {
        return vec![Line::from(Span::styled(
            "本周还没有答题记录",
            theme::muted(),
        ))];
    }
    let full: Vec<(usize, Vec<Span<'static>>)> = days
        .iter()
        .enumerate()
        .map(|(index, day)| day_part(day, index == 0, true))
        .collect();
    let full_width: usize =
        full.iter().map(|(w, _)| *w).sum::<usize>() + full.len().saturating_sub(1);
    if usize::from(width) >= full_width {
        return vec![join_parts(full, width)];
    }

    let compact: Vec<(usize, Vec<Span<'static>>)> =
        days.iter().map(|day| day_part(day, false, false)).collect();
    let compact_width: usize =
        compact.iter().map(|(w, _)| *w).sum::<usize>() + compact.len().saturating_sub(1);
    if usize::from(width) >= compact_width {
        return vec![join_parts(compact, width)];
    }

    // 太窄：前 4 天一行、后 3 天一行（80 列以下才走到这里）。
    let split = days.len().div_ceil(2);
    let mut first = compact;
    let rest = first.split_off(split);
    let mut lines = vec![join_parts(first, width)];
    if !rest.is_empty() {
        lines.push(join_parts(rest, width));
    }
    lines
}

/// 一天的文字片段与显示宽度。`full` 用 `周一 12 题`，否则用 `一12`。
fn day_part(day: &DayCount, first: bool, full: bool) -> (usize, Vec<Span<'static>>) {
    let label = if full {
        day.label.clone()
    } else {
        day.label.trim_start_matches('周').to_string()
    };
    let count = thousands(day.count);
    let suffix = if full && first { " 题" } else { "" };
    let separator = " ";
    let plain_width = ui::display_width(&label)
        + separator.len()
        + ui::display_width(&count)
        + ui::display_width(suffix);
    let spans = vec![
        Span::styled(label, theme::body()),
        Span::raw(separator),
        Span::styled(count, theme::number()),
        Span::styled(suffix.to_string(), theme::body()),
    ];
    (plain_width, spans)
}

/// 把若干片段按剩余宽度均匀摊开成一行（设计稿的 justify-content: space-between）。
fn join_parts(parts: Vec<(usize, Vec<Span<'static>>)>, width: u16) -> Line<'static> {
    let gaps = parts.len().saturating_sub(1);
    let content: usize = parts.iter().map(|(w, _)| *w).sum();
    let slack = usize::from(width).saturating_sub(content + gaps);
    let base = slack.checked_div(gaps).unwrap_or(0);
    let extra = slack.checked_rem(gaps).unwrap_or(0);
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (index, (_, part)) in parts.into_iter().enumerate() {
        if index > 0 {
            let pad = 1 + base + if index <= extra { 1 } else { 0 };
            spans.push(Span::raw(" ".repeat(pad)));
        }
        spans.extend(part);
    }
    Line::from(spans)
}

fn trend_line(app: &Home, width: u16) -> Line<'static> {
    let days = &app.data.week_days;
    let max = days.iter().map(|day| day.count).max().unwrap_or(0);
    if max <= 0 {
        return Line::from(Span::styled("本周还没有答题记录", theme::muted()));
    }
    let width = usize::from(width);
    if width == 0 || days.is_empty() {
        return Line::from("");
    }
    // 每天固定一格（格子宽度 = 整行 / 天数），格内高度按「该天 / 七日最大题量」画竖条。
    // 这样单日作答只会占一格，不会把整行拉成一条通栏实心条。
    let cell = (width / days.len()).max(1);
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for day in days {
        let room = width.saturating_sub(used);
        if room == 0 {
            break;
        }
        let slot = cell.min(room);
        let filled = if day.count > 0 {
            ((day.count as f64 / max as f64) * slot as f64)
                .round()
                .max(1.0) as usize
        } else {
            0
        };
        let filled = filled.min(slot);
        if filled > 0 {
            spans.push(Span::styled("█".repeat(filled), theme::bar()));
        }
        if slot > filled {
            spans.push(Span::raw(" ".repeat(slot - filled)));
        }
        used += slot;
    }
    Line::from(spans)
}

fn week_summary(app: &Home) -> Line<'static> {
    let data = &app.data;
    Line::from(vec![
        num(data.week_days.len() as i64),
        body(" 日 "),
        num(data.week_answered),
        body(" 题 · "),
        num(data.week_pct().round() as i64),
        body("% 正确"),
    ])
}

// ============================================================
// 底栏
// ============================================================

fn draw_hint(frame: &mut Frame, area: Rect) {
    if area.width == 0 {
        return;
    }
    const HINTS: [(&str, &str); 4] = [("j/k", "移动"), ("r", "刷新"), ("?", "帮助"), ("q", "退出")];
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (index, (key, desc)) in HINTS.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" · ", theme::muted()));
        }
        spans.push(Span::styled(*key, theme::key()));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(*desc, theme::muted()));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_status(frame: &mut Frame, area: Rect, app: &Home) {
    if area.width == 0 {
        return;
    }
    let [left, right] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(10)]).areas(area);
    let left_line = match &app.status {
        Status::Error(message) => {
            Line::from(Span::styled(format!("错误：{message}"), theme::bad()))
        }
        Status::Online | Status::Refreshing => Line::from(vec![
            Span::styled("已连接", theme::muted()),
            Span::styled(" · ", theme::muted()),
            Span::styled(app.synced_at.clone(), theme::number()),
            Span::styled(" 同步", theme::muted()),
        ]),
    };
    frame.render_widget(Paragraph::new(left_line), left);

    let (dot, label, style) = match app.status {
        Status::Online => ("●", "在线", theme::ok()),
        Status::Refreshing => ("◐", "刷新中", theme::warn()),
        Status::Error(_) => ("✗", "错误", theme::bad()),
    };
    let lamp = Line::from(vec![
        Span::styled(dot, style),
        Span::raw(" "),
        Span::styled(label, theme::muted()),
    ])
    .alignment(Alignment::Right);
    frame.render_widget(Paragraph::new(lamp), right);
}

// ============================================================
// 小工具
// ============================================================

fn panel(title: Line<'static>, focused: bool) -> Block<'static> {
    let border = if focused {
        theme::border_focus()
    } else {
        theme::border()
    };
    // 标题嵌在框线上，左右各留一格（设计稿 .bt 的 padding: 0 4px）。
    let mut spans = vec![Span::raw(" ")];
    spans.extend(title.spans);
    spans.push(Span::raw(" "));
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(border)
        .style(theme::panel_bg())
        .title(Line::from(spans))
}

fn body(text: &str) -> Span<'static> {
    Span::styled(text.to_string(), theme::body())
}

fn num(value: i64) -> Span<'static> {
    Span::styled(thousands(value), theme::number())
}

fn num_span_str(text: String) -> Span<'static> {
    Span::styled(text, theme::number())
}

fn plain_span(text: String) -> Span<'static> {
    Span::raw(text)
}

fn right_line(span: Span<'static>) -> Text<'static> {
    Text::from(vec![Line::from(vec![span])]).alignment(Alignment::Right)
}

fn right_cell(text: &str) -> Cell<'static> {
    right_line(Span::raw(text.to_string())).into()
}

fn bar_split(pct: f64, width: usize) -> (usize, usize) {
    let pct = pct.clamp(0.0, 100.0);
    let filled = ((pct / 100.0) * width as f64).round() as usize;
    (filled.min(width), width.saturating_sub(filled.min(width)))
}

/// 普通行的进度条：已答完部分是品牌色，空槽是弱化色。
fn progress_bar(pct: f64, width: usize) -> Line<'static> {
    let (filled, empty) = bar_split(pct, width);
    let mut spans: Vec<Span<'static>> = Vec::new();
    if filled > 0 {
        spans.push(Span::styled("▰".repeat(filled), theme::bar()));
    }
    if empty > 0 {
        spans.push(Span::styled("▱".repeat(empty), theme::muted()));
    }
    Line::from(spans)
}

/// 选中行的进度条：不上色，交给整行高亮统一覆盖。
fn plain_bar(pct: f64, width: usize) -> Line<'static> {
    let (filled, empty) = bar_split(pct, width);
    Line::from(vec![
        Span::raw("▰".repeat(filled)),
        Span::raw("▱".repeat(empty)),
    ])
}

/// 千分位：`28665` → `28,665`。
fn thousands(value: i64) -> String {
    let negative = value < 0;
    let digits = value.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    if negative {
        format!("-{out}")
    } else {
        out
    }
}

/// 秒 → `mm:ss`（超过 60 分钟继续按分钟累计）。
fn mmss(seconds: u64) -> String {
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

#[cfg(test)]
mod tests {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    use super::*;

    fn sample_data() -> HomeData {
        HomeData {
            bank_total: 28_665,
            module_count: 6,
            image_total: 10_892,
            today_answered: 12,
            today_correct: 9,
            week_answered: 84,
            week_correct: 54,
            due: 12,
            overdue: 1,
            wrong_total: 38,
            wrong_top: Some(("常识判断".to_string(), 12)),
            streak: 12,
            modules: vec![
                ModuleStat {
                    module: "判断推理".to_string(),
                    total: 8_198,
                    answered: 100,
                    correct: 55,
                },
                ModuleStat {
                    module: "言语理解与表达".to_string(),
                    total: 7_646,
                    answered: 100,
                    correct: 61,
                },
                ModuleStat {
                    module: "常识判断".to_string(),
                    total: 4_882,
                    answered: 100,
                    correct: 68,
                },
                ModuleStat {
                    module: "资料分析".to_string(),
                    total: 3_606,
                    answered: 100,
                    correct: 72,
                },
                ModuleStat {
                    module: "数量关系".to_string(),
                    total: 3_247,
                    answered: 100,
                    correct: 41,
                },
                ModuleStat {
                    module: "政治理论".to_string(),
                    total: 1_086,
                    answered: 100,
                    correct: 63,
                },
            ],
            week_days: vec![
                DayCount {
                    label: "周一".to_string(),
                    count: 8,
                },
                DayCount {
                    label: "周二".to_string(),
                    count: 12,
                },
                DayCount {
                    label: "周三".to_string(),
                    count: 0,
                },
                DayCount {
                    label: "周四".to_string(),
                    count: 15,
                },
                DayCount {
                    label: "周五".to_string(),
                    count: 9,
                },
                DayCount {
                    label: "周六".to_string(),
                    count: 22,
                },
                DayCount {
                    label: "周日".to_string(),
                    count: 18,
                },
            ],
            resume: Some(ResumeInfo {
                title: "2025 山东".to_string(),
                cursor: 43,
                total: 90,
                elapsed_secs: 21 * 60 + 7,
            }),
            elapsed_ms: 412,
        }
    }

    fn sample_home() -> Home {
        Home::with_synced_at(sample_data(), "12:03".to_string())
    }

    fn render(app: &Home, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("测试终端");
        terminal
            .draw(|frame| draw(frame, app))
            .expect("首页应能渲染一帧");
        let buffer = terminal.backend().buffer();
        buffer
            .content()
            .chunks(width as usize)
            .map(row_text)
            .collect()
    }

    /// 一行 cell → 文本。
    ///
    /// `TestBackend` 里一个 CJK 字符占两格：第一格是字形，第二格被 reset 成空格。
    /// 直接拼 symbol 会得到「刷 题」这种带空格的串，所以宽字形的续格要跳过；
    /// 字形之间真实的空格原样保留。
    fn row_text(cells: &[ratatui::buffer::Cell]) -> String {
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

    #[test]
    fn renders_the_home_screen_key_copy() {
        let app = sample_home();
        let screen = render(&app, 100, 30).join("\n");
        assert!(screen.contains("刷题"), "标题栏缺品牌名：\n{screen}");
        assert!(screen.contains("模块"), "缺「模块」面板：\n{screen}");
        assert!(screen.contains("今日"), "缺头部键值区：\n{screen}");
        assert!(screen.contains("28,665"), "题库数字应带千分位：\n{screen}");
        assert!(screen.contains("判断推理"), "缺模块行：\n{screen}");
        assert!(screen.contains("本周"), "缺「本周」面板：\n{screen}");
        assert!(screen.contains("继续"), "缺「继续」面板：\n{screen}");
        assert!(screen.contains("2025 山东"), "缺可续套卷标题：\n{screen}");
        assert!(screen.contains("j/k"), "缺底栏键位提示：\n{screen}");
        assert!(screen.contains("在线"), "缺状态灯：\n{screen}");
    }

    #[test]
    fn selected_row_uses_the_focus_background() {
        let app = sample_home();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("测试终端");
        terminal.draw(|frame| draw(frame, &app)).expect("渲染");
        let buffer = terminal.backend().buffer();
        let focus = theme::palette().border_focus;
        let filled = buffer
            .content()
            .iter()
            .filter(|cell| cell.bg == focus)
            .count();
        assert!(filled >= 40, "选中行应整行铺聚焦色底，实际只有 {filled} 格");
        assert!(
            buffer.content().iter().any(|cell| cell.symbol() == "▌"),
            "选中行缺行首高亮条"
        );
    }

    #[test]
    fn renders_80x24_without_clipping_the_key_data() {
        let app = sample_home();
        let screen = render(&app, 80, 24).join("\n");
        assert!(screen.contains("刷题"), "80×24 缺标题栏：\n{screen}");
        assert!(screen.contains("今日"), "80×24 缺头部键值：\n{screen}");
        assert!(screen.contains("模块"), "80×24 缺模块面板：\n{screen}");
        assert!(screen.contains("28,665"), "80×24 缺题库数字：\n{screen}");
    }

    #[test]
    fn body_panels_use_the_panel_background() {
        let app = sample_home();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("测试终端");
        terminal.draw(|frame| draw(frame, &app)).expect("渲染");
        let buffer = terminal.backend().buffer();
        let panel = theme::palette().panel;
        let bg = |x: u16, y: u16| buffer.content()[usize::from(y) * 100 + usize::from(x)].bg;
        // 左面板表格行以下、右面板「继续」空白处：都应是面板底色，而不是页面底色。
        assert_eq!(bg(10, 22), panel, "左面板空白处应铺面板底色");
        assert_eq!(bg(60, 22), panel, "右面板空白处应铺面板底色");
    }

    #[test]
    fn modules_are_ordered_by_question_count() {
        let screen = render(&sample_home(), 100, 30).join("\n");
        let first = screen.find("判断推理").expect("判断推理应在屏上");
        let last = screen.find("政治理论").expect("政治理论应在屏上");
        assert!(first < last, "模块应按题量从多到少排：\n{screen}");
    }

    #[test]
    fn empty_resume_shows_the_empty_state() {
        let mut data = sample_data();
        data.resume = None;
        let app = Home::with_synced_at(data, "12:03".to_string());
        let screen = render(&app, 100, 30).join("\n");
        assert!(
            screen.contains("没有正在进行的套卷"),
            "缺空态文案：\n{screen}"
        );
    }

    #[test]
    fn selection_stays_within_the_module_list() {
        let mut app = sample_home();
        app.move_selection(-1);
        assert_eq!(app.selected, 0);
        app.move_selection(100);
        assert_eq!(app.selected, app.data.modules.len() - 1);
        app.move_selection(1);
        assert_eq!(app.selected, app.data.modules.len() - 1);
    }

    #[test]
    fn error_status_replaces_the_status_line() {
        let mut app = sample_home();
        app.apply_error("连接中断".to_string());
        assert_eq!(app.status, Status::Error("连接中断".to_string()));
        let screen = render(&app, 100, 30).join("\n");
        assert!(
            screen.contains("连接中断"),
            "错误文本应出现在状态行：\n{screen}"
        );
        assert!(screen.contains("错误"), "错误灯应出现：\n{screen}");
    }

    #[test]
    fn trend_bar_gives_every_day_one_fixed_slot() {
        let mut data = sample_data();
        for day in &mut data.week_days {
            day.count = 0;
        }
        data.week_days.last_mut().expect("7 天").count = 2;
        let app = Home::with_synced_at(data, "12:03".to_string());
        let line = trend_line(&app, 56);
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(ui::display_width(&text), 56, "趋势条应正好占满一行");
        assert_eq!(text.matches('█').count(), 8, "单日满格应只有一格宽（56/7）");
        assert!(text.starts_with(' '), "前 6 天没作答应留空格");
        assert!(text.ends_with(&"█".repeat(8)), "竖条应落在最后一天那格");
    }

    #[test]
    fn trend_bar_shows_empty_state_without_answers() {
        let mut data = sample_data();
        for day in &mut data.week_days {
            day.count = 0;
        }
        let app = Home::with_synced_at(data, "12:03".to_string());
        let line = trend_line(&app, 56);
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(text, "本周还没有答题记录");
    }

    #[test]
    fn toggle_help_flips_the_overlay() {
        let mut app = sample_home();
        assert!(!app.show_help);
        app.toggle_help();
        assert!(app.show_help);
        app.toggle_help();
        assert!(!app.show_help);
    }

    #[test]
    fn help_overlay_lists_the_reachable_keys() {
        let mut app = sample_home();
        app.show_help = true;
        let screen = render(&app, 100, 30).join("\n");
        assert!(screen.contains("重新取数"), "帮助缺 r 的说明：\n{screen}");
        assert!(
            screen.contains("上下移动模块高亮"),
            "帮助缺 j/k 的说明：\n{screen}"
        );
        assert!(screen.contains("关闭本帮助"), "帮助缺 esc 说明：\n{screen}");
    }

    #[test]
    fn thousands_groups_by_three() {
        assert_eq!(thousands(28_665), "28,665");
        assert_eq!(thousands(8_198), "8,198");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_000), "1,000");
        assert_eq!(thousands(0), "0");
    }
}
