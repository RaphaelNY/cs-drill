//! `:` 命令面板：底部锚定的浮层，输入即过滤，回车执行。
//!
//! 面板只负责「挑一条命令行」，执行与结果展示由外壳（`tui/mod.rs`）与
//! [`crate::tui::commands`] 负责——这样面板本身可以单测，不碰数据库。

use crate::tui::commands::{self, CommandSpec};
use crate::tui::theme;
use crate::ui::pad_display;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use ratatui::Frame;

/// 面板上的一次按键结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteAction {
    /// 只改了输入/选中，外壳不必做事。
    None,
    /// 关掉面板回到首页。
    Close,
    /// 执行这条命令行。
    Run(String),
}

/// 命令面板状态。
#[derive(Debug, Clone)]
pub struct Palette {
    input: String,
    selected: usize,
    matches: Vec<&'static CommandSpec>,
}

impl Default for Palette {
    fn default() -> Self {
        Self::new()
    }
}

impl Palette {
    /// 空输入、选中第一条。
    pub fn new() -> Self {
        let mut palette = Self {
            input: String::new(),
            selected: 0,
            matches: Vec::new(),
        };
        palette.refilter();
        palette
    }

    /// 当前输入串。
    pub fn input(&self) -> &str {
        &self.input
    }

    /// 当前过滤结果。
    pub fn matches(&self) -> &[&'static CommandSpec] {
        &self.matches
    }

    /// 当前选中项（0 起）。
    pub fn selected(&self) -> usize {
        self.selected
    }

    /// 处理一次按键。
    pub fn handle_key(&mut self, key: KeyEvent) -> PaletteAction {
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => PaletteAction::Close,
            (KeyCode::Enter, _) => self.submit(),
            (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::CONTROL) => {
                self.selected = self.selected.saturating_sub(1);
                PaletteAction::None
            }
            (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::CONTROL) => {
                if self.selected + 1 < self.matches.len() {
                    self.selected += 1;
                }
                PaletteAction::None
            }
            (KeyCode::Backspace, _) => {
                self.input.pop();
                self.refilter();
                PaletteAction::None
            }
            (KeyCode::Char(ch), modifiers) if !modifiers.contains(KeyModifiers::CONTROL) => {
                self.input.push(ch);
                self.refilter();
                PaletteAction::None
            }
            _ => PaletteAction::None,
        }
    }

    /// 回车：有输入就执行输入，没输入就执行选中项的用法串。
    fn submit(&self) -> PaletteAction {
        let typed = self.input.trim();
        if !typed.is_empty() {
            return PaletteAction::Run(typed.to_string());
        }
        match self.matches.get(self.selected) {
            Some(spec) => PaletteAction::Run(spec.usage.to_string()),
            None => PaletteAction::None,
        }
    }

    /// 输入变化后重算候选，选中项尽量停在原来的位置（不越过末尾）。
    fn refilter(&mut self) {
        self.matches = commands::filter(&self.input);
        if self.matches.is_empty() {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(self.matches.len() - 1);
        }
    }

    /// 底部锚定的浮层：输入行 + 候选列表。
    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        if area.width < 20 || area.height < 6 {
            return;
        }
        const VISIBLE: usize = 8;
        let rows = self.matches.len().min(VISIBLE);
        let width = area.width.saturating_sub(8).clamp(24, 78);
        let height = (rows as u16 + 3).min(area.height);
        let popup = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + area.height.saturating_sub(height + 1),
            width,
            height,
        );
        frame.render_widget(Clear, popup);

        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::border_focus())
            .style(theme::panel_bg())
            .title(Line::from(vec![
                Span::raw(" "),
                Span::styled("命令", theme::title()),
                Span::raw(" "),
            ]));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        if inner.height == 0 {
            return;
        }

        let mut lines: Vec<Line<'static>> = Vec::new();
        lines.push(Line::from(vec![
            Span::styled(":", theme::key()),
            Span::raw(" "),
            Span::styled(self.input.clone(), theme::body()),
            Span::styled("█", theme::muted()),
        ]));
        let row_width = usize::from(inner.width).max(12);
        // 窗口跟着选中项滚动：选中项永远在可见的 8 行里，光标不会掉出面板。
        let start = self.selected.saturating_sub(VISIBLE - 1);
        for (index, spec) in self.matches.iter().enumerate().skip(start).take(VISIBLE) {
            let selected = index == self.selected;
            let style = if selected {
                theme::cursor_row()
            } else {
                theme::body()
            };
            let name = pad_display(spec.name, 10);
            // 选中行要铺满整行底色，所以把说明补到面板内宽。
            let desc = pad_display(spec.desc, row_width.saturating_sub(10));
            lines.push(Line::from(vec![
                Span::styled(name, style.add_modifier(Modifier::BOLD)),
                Span::styled(desc, style),
            ]));
        }
        if self.matches.is_empty() {
            lines.push(Line::from(Span::styled(
                "没有匹配的命令",
                theme::muted(),
            )));
        }
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn typing_filters_the_catalog() {
        let mut palette = Palette::new();
        assert!(palette.matches().len() > 3, "目录不该是空的");
        for ch in "pap".chars() {
            palette.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(palette.input(), "pap");
        assert!(
            palette.matches().iter().all(|spec| spec.name.contains("pap")),
            "过滤结果应只剩含 pap 的命令"
        );
    }

    #[test]
    fn enter_runs_typed_line_or_selected_usage() {
        let mut palette = Palette::new();
        for ch in "stats".chars() {
            palette.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(
            palette.handle_key(key(KeyCode::Enter)),
            PaletteAction::Run("stats".into())
        );

        let mut empty = Palette::new();
        let first = empty.matches().first().expect("目录非空").usage.to_string();
        assert_eq!(
            empty.handle_key(key(KeyCode::Enter)),
            PaletteAction::Run(first)
        );
    }

    #[test]
    fn backspace_and_esc_behave() {
        let mut palette = Palette::new();
        palette.handle_key(key(KeyCode::Char('s')));
        palette.handle_key(key(KeyCode::Backspace));
        assert_eq!(palette.input(), "");
        assert_eq!(palette.handle_key(key(KeyCode::Esc)), PaletteAction::Close);
    }

    #[test]
    fn selection_never_runs_past_the_list() {
        let mut palette = Palette::new();
        for _ in 0..50 {
            palette.handle_key(key(KeyCode::Down));
        }
        assert!(palette.selected() < palette.matches().len());
        for _ in 0..50 {
            palette.handle_key(key(KeyCode::Up));
        }
        assert_eq!(palette.selected(), 0);
    }
}
