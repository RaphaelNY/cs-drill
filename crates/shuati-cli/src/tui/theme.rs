//! 全屏界面的配色与语义样式。
//!
//! 色板取自 `docs/research/mockup/README.md`（120×34 设计稿同款）。
//!
//! 约定：画面代码只谈"这是什么"（标题 / 正文 / 数字 / 边框 / 选中行……），
//! 颜色只在这里出现。这样换皮肤时改一个 `Palette` 就够了。

use ratatui::style::{Color, Modifier, Style};

use crate::ui::Tone;

/// 设计稿色板。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    /// 页面底色
    pub bg: Color,
    /// 面板底色
    pub panel: Color,
    /// 普通边框
    pub border: Color,
    /// 聚焦面板边框
    pub border_focus: Color,
    /// 正文
    pub text: Color,
    /// 弱化文字
    pub muted: Color,
    /// 标题 / 品牌
    pub title: Color,
    /// 数字
    pub number: Color,
    /// 答对 / 在线
    pub ok: Color,
    /// 答错 / 错误
    pub bad: Color,
    /// 键位
    pub key: Color,
}

/// 设计稿色板实例。
pub const DESIGN: Palette = Palette {
    bg: Color::Rgb(0x15, 0x16, 0x1c),
    panel: Color::Rgb(0x1a, 0x1b, 0x22),
    border: Color::Rgb(0x2c, 0x2e, 0x3a),
    border_focus: Color::Rgb(0xbb, 0x9a, 0xf7),
    text: Color::Rgb(0xc9, 0xcc, 0xd6),
    muted: Color::Rgb(0x6b, 0x70, 0x80),
    title: Color::Rgb(0x7d, 0xcf, 0xff),
    number: Color::Rgb(0xe0, 0xaf, 0x68),
    ok: Color::Rgb(0x9e, 0xce, 0x6a),
    bad: Color::Rgb(0xf7, 0x76, 0x8e),
    key: Color::Rgb(0x7a, 0xa2, 0xf7),
};

/// 当前色板。
pub fn palette() -> &'static Palette {
    &DESIGN
}

/// 标题 / 品牌：加粗的品牌色。
pub fn title() -> Style {
    Style::new().fg(DESIGN.title).add_modifier(Modifier::BOLD)
}

/// 正文。
pub fn body() -> Style {
    Style::new().fg(DESIGN.text)
}

/// 弱化文字（键名说明、时间、空态）。
pub fn muted() -> Style {
    Style::new().fg(DESIGN.muted)
}

/// 数字（题量、百分比、用时……）。
pub fn number() -> Style {
    Style::new().fg(DESIGN.number)
}

/// 正确 / 在线。
pub fn ok() -> Style {
    Style::new().fg(DESIGN.ok)
}

/// 错误 / 答错。
pub fn bad() -> Style {
    Style::new().fg(DESIGN.bad)
}

/// 过渡态（刷新中）。
pub fn warn() -> Style {
    Style::new().fg(DESIGN.number)
}

/// 键位提示里的键名。
pub fn key() -> Style {
    Style::new().fg(DESIGN.key)
}

/// 进度条 / 趋势条填充色（品牌色，不加粗）。
pub fn bar() -> Style {
    Style::new().fg(DESIGN.title)
}

/// 普通面板边框。
pub fn border() -> Style {
    Style::new().fg(DESIGN.border)
}

/// 聚焦面板边框。
pub fn border_focus() -> Style {
    Style::new().fg(DESIGN.border_focus)
}

/// 选中行：整行聚焦色底 + 面板色前景 + 加粗。
pub fn cursor_row() -> Style {
    Style::new()
        .fg(DESIGN.panel)
        .bg(DESIGN.border_focus)
        .add_modifier(Modifier::BOLD)
}

/// 表头行：数字色，不加粗。
pub fn header_row() -> Style {
    Style::new().fg(DESIGN.number)
}

/// 整屏底色。
pub fn page_bg() -> Style {
    Style::new().bg(DESIGN.bg)
}

/// 面板（边框 + 内部）底色。
pub fn panel_bg() -> Style {
    Style::new().bg(DESIGN.panel).fg(DESIGN.text)
}

/// `ui::Tone`（行内输出的语义色）到全屏主题的映射。
///
/// 这是行内视觉层与全屏视觉层之间唯一的一层桥：`Title` 加粗品牌色，
/// `Accent` 用品牌色不加粗（与行内的青色强调同义），其余按语义对应。
pub fn tone_style(tone: Tone) -> Style {
    match tone {
        Tone::Title => title(),
        Tone::Accent => Style::new().fg(DESIGN.title),
        Tone::Ok => ok(),
        Tone::Bad => bad(),
        Tone::Warn => warn(),
        Tone::Dim => muted(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tone_style_maps_every_tone_to_the_palette() {
        let title = tone_style(Tone::Title);
        assert_eq!(title.fg, Some(DESIGN.title));
        assert!(title.add_modifier.contains(Modifier::BOLD), "Title 应加粗");

        let accent = tone_style(Tone::Accent);
        assert_eq!(accent.fg, Some(DESIGN.title));
        assert!(
            !accent.add_modifier.contains(Modifier::BOLD),
            "Accent 只上色不加粗"
        );

        assert_eq!(tone_style(Tone::Ok).fg, Some(DESIGN.ok));
        assert_eq!(tone_style(Tone::Bad).fg, Some(DESIGN.bad));
        assert_eq!(tone_style(Tone::Warn).fg, Some(DESIGN.number));
        assert_eq!(tone_style(Tone::Dim).fg, Some(DESIGN.muted));
    }

    #[test]
    fn selected_row_is_focus_filled() {
        let style = cursor_row();
        assert_eq!(style.bg, Some(DESIGN.border_focus));
        assert_eq!(style.fg, Some(DESIGN.panel));
        assert!(style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn palette_is_truecolor_and_matches_the_mockup() {
        // 设计稿色板（docs/research/mockup/README.md）逐项核对，避免手滑改错亮度。
        assert_eq!(DESIGN.bg, Color::Rgb(0x15, 0x16, 0x1c));
        assert_eq!(DESIGN.panel, Color::Rgb(0x1a, 0x1b, 0x22));
        assert_eq!(DESIGN.border, Color::Rgb(0x2c, 0x2e, 0x3a));
        assert_eq!(DESIGN.border_focus, Color::Rgb(0xbb, 0x9a, 0xf7));
        assert_eq!(DESIGN.text, Color::Rgb(0xc9, 0xcc, 0xd6));
        assert_eq!(DESIGN.muted, Color::Rgb(0x6b, 0x70, 0x80));
        assert_eq!(DESIGN.title, Color::Rgb(0x7d, 0xcf, 0xff));
        assert_eq!(DESIGN.number, Color::Rgb(0xe0, 0xaf, 0x68));
        assert_eq!(DESIGN.ok, Color::Rgb(0x9e, 0xce, 0x6a));
        assert_eq!(DESIGN.bad, Color::Rgb(0xf7, 0x76, 0x8e));
        assert_eq!(DESIGN.key, Color::Rgb(0x7a, 0xa2, 0xf7));
    }
}
