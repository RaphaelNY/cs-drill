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

pub mod color;
pub mod layout;
pub mod question;

pub use color::{bar_tone, color_enabled, paint, set_color_override, Tone};
pub use layout::{
    bar, bar_list, badge, display_width, fmt_clock, kv, pad_display, pad_display_right, pct, rule,
    rule_at, rule_line, section, status_line, terminal_width,
};
pub use question::{
    format_answer, show_question, show_question_at, show_verdict, stem_preview, summary_card,
    summary_card_at, type_label,
};

#[cfg(test)]
mod tests {
    use super::*;
    use shuati_core::model::{Question, QuestionOption};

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
