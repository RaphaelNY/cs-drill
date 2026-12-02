//! 命令输出面板：把 `:` 面板跑出来的文本装进可滚动的一屏。
//!
//! 命令的输出来自既有 `flow`（它们只认 `impl Write`），所以在 TUI 里先落到字符串、
//! 再交给这个面板显示——逻辑一份不重写，观感由这里统一。

use crate::tui::theme;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph};
use ratatui::Frame;

/// 输出面板上的一次按键结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputAction {
    /// 只滚动了内容。
    None,
    /// 关掉面板回到首页。
    Close,
}

/// 一屏只读文本。
#[derive(Debug, Clone)]
pub struct OutputPane {
    title: String,
    /// 已解析出样式的行（解析不了就当纯文本）
    lines: Vec<Line<'static>>,
    scroll: usize,
}

impl OutputPane {
    /// 用一段文本建立面板；空文本给一行「（无输出）」。
    pub fn new(title: impl Into<String>, text: &str) -> Self {
        let mut lines: Vec<Line<'static>> = text
            .lines()
            .map(|line| parse_ansi_line(line.trim_end()))
            .collect();
        while lines.last().is_some_and(|line| line.spans.iter().all(|span| span.content.is_empty())) {
            lines.pop();
        }
        if lines.is_empty() {
            lines.push(Line::from("（无输出）"));
        }
        Self {
            title: title.into(),
            lines,
            scroll: 0,
        }
    }

    /// 面板标题。
    pub fn title(&self) -> &str {
        &self.title
    }

    /// 内容行数。
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// 当前滚动位置（0 起）。
    pub fn scroll(&self) -> usize {
        self.scroll
    }

    /// 处理一次按键：`j/k`、翻页、首尾、`esc`/`q` 关闭。
    pub fn handle_key(&mut self, key: KeyEvent) -> OutputAction {
        let last = self.lines.len().saturating_sub(1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => OutputAction::Close,
            KeyCode::Char('j') | KeyCode::Down => {
                self.scroll = (self.scroll + 1).min(last);
                OutputAction::None
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.scroll = self.scroll.saturating_sub(1);
                OutputAction::None
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                self.scroll = (self.scroll + 10).min(last);
                OutputAction::None
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_sub(10);
                OutputAction::None
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.scroll = 0;
                OutputAction::None
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.scroll = last;
                OutputAction::None
            }
            _ => OutputAction::None,
        }
    }

    /// 整屏绘制：标题框 + 文本 + 两行底栏。
    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let [body, hint_row, status_row] = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);

        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::border_focus())
            .style(theme::panel_bg())
            .title(Line::from(vec![
                Span::raw(" "),
                Span::styled(self.title.clone(), theme::title()),
                Span::raw(" "),
            ]));
        let inner = block.inner(body);
        frame.render_widget(block, body);

        let paragraph = Paragraph::new(self.lines.clone())
            .scroll((self.scroll.min(u16::MAX as usize) as u16, 0));
        frame.render_widget(paragraph, inner);

        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("j/k", theme::key()),
                Span::styled(" 滚动 · ", theme::muted()),
                Span::styled("空格", theme::key()),
                Span::styled(" 翻页 · ", theme::muted()),
                Span::styled("g/G", theme::key()),
                Span::styled(" 首尾 · ", theme::muted()),
                Span::styled("esc", theme::key()),
                Span::styled(" 返回", theme::muted()),
            ])),
            hint_row,
        );
        let status = format!("{} 行 · 第 {}/{} 行", self.lines.len(), self.scroll + 1, self.lines.len());
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(status, theme::muted()),
                Span::styled(
                    format!(
                        "{:>width$}",
                        "● 已加载",
                        width = usize::from(area.width).saturating_sub(12)
                    ),
                    theme::ok(),
                ),
            ])),
            status_row,
        );
    }
}

/// 把一行 ANSI 文本解析成带样式的 `Line`。
///
/// 只认 `ui.rs` 实际会吐的几个 SGR：`0` 重置、`1` 加粗、`2` 弱化、`22` 取消、
/// `31–36` 前六色、`39` 默认色。认不出的序列原样丢弃——输出面板宁可素一点，也不能漏出乱码。
fn parse_ansi_line(line: &str) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut style = Style::default();
    let mut rest = line;
    loop {
        match rest.find('\x1b') {
            None => {
                if !rest.is_empty() {
                    spans.push(Span::styled(rest.to_string(), style));
                }
                break;
            }
            Some(pos) => {
                if pos > 0 {
                    spans.push(Span::styled(rest[..pos].to_string(), style));
                }
                let after = &rest[pos..];
                let Some(end) = after.find('m') else {
                    break;
                };
                let params = after.get(2..end).unwrap_or("");
                for param in params.split(';') {
                    match param {
                        "0" => style = Style::default(),
                        "1" => style = style.add_modifier(Modifier::BOLD),
                        "2" => style = style.add_modifier(Modifier::DIM),
                        "22" => style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
                        "31" => style = style.fg(Color::Red),
                        "32" => style = style.fg(Color::Green),
                        "33" => style = style.fg(Color::Yellow),
                        "34" => style = style.fg(Color::Blue),
                        "35" => style = style.fg(Color::Magenta),
                        "36" => style = style.fg(Color::Cyan),
                        "39" => style = style.fg(Color::Reset),
                        _ => {}
                    }
                }
                rest = &after[end + 1..];
            }
        }
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyModifiers;
    use ratatui::Terminal;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn empty_text_gets_a_placeholder_line() {
        let pane = OutputPane::new("统计", "  \n\n");
        assert_eq!(pane.line_count(), 1);
    }

    #[test]
    fn scroll_is_clamped_and_keys_work() {
        let mut pane = OutputPane::new("统计", "a\nb\nc");
        for _ in 0..10 {
            assert_eq!(pane.handle_key(key(KeyCode::Char('j'))), OutputAction::None);
        }
        assert_eq!(pane.scroll(), 2, "滚到底就停住");
        assert_eq!(pane.handle_key(key(KeyCode::Char('g'))), OutputAction::None);
        assert_eq!(pane.scroll(), 0);
        assert_eq!(pane.handle_key(key(KeyCode::Char('G'))), OutputAction::None);
        assert_eq!(pane.scroll(), 2);
        assert_eq!(pane.handle_key(key(KeyCode::Esc)), OutputAction::Close);
    }

    #[test]
    fn ansi_colors_and_bold_become_styles() {
        let pane = OutputPane::new("t", "\x1b[1m标题\x1b[0m 普通 \x1b[32m对\x1b[0m");
        let line = &pane.lines[0];
        assert_eq!(line.spans[0].content, "标题");
        assert!(line.spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(line.spans[2].style.fg, Some(Color::Green));
        // 转义序列本身不能漏进文本
        let text: String = line.spans.iter().map(|s| s.content.to_string()).collect();
        assert!(!text.contains('\x1b'), "{text:?}");
    }

    #[test]
    fn renders_title_and_body() {
        let pane = OutputPane::new("统计", "题库 28,665 题");
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).expect("测试终端");
        terminal
            .draw(|frame| pane.draw(frame, frame.area()))
            .expect("渲染");
        let buffer = terminal.backend().buffer();
        let text: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
        // CJK 在缓冲区里占两格、第二格是空格，断言前先去掉空格再比。
        let compact: String = text.chars().filter(|ch| *ch != ' ').collect();
        assert!(compact.contains("统计"), "{text}");
        assert!(compact.contains("28,665"), "{text}");
    }
}
