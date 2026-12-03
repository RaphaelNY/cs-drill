//! 题面与判分反馈的排版：题型标签、题干摘要、题面、判分行、回合结束卡片。
//!
//! 颜色与宽度来自 [`super::color`] / [`super::layout`]；`*_at` 系列接受显式宽度，
//! 供全屏界面按面板宽度渲染。

use super::color::{bar_tone, paint, Tone};
use super::layout::{badge, bar, fmt_clock, pct, rule_at, rule_line, terminal_width};
use crate::render::html_to_text;
use shuati_core::model::Question;
use std::io::{self, Write};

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
