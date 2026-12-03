//! 颜色：语义色 [`Tone`]、颜色开关与 ANSI 上色。
//!
//! 颜色关掉（`NO_COLOR` / `TERM=dumb` / 非终端）时 [`paint`] 原样返回文本，
//! 排版仍靠框线与对齐撑住。

use std::io::{self, IsTerminal};
use std::sync::atomic::{AtomicI8, Ordering};
use std::sync::OnceLock;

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
