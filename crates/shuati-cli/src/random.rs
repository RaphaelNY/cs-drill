//! 全随机无限刷题：`random [-i|--images] [本轮题量]`，抽到哪算哪，随时 `q` 结束。
//!
//! # 为什么没有题量快照
//! 练习 / 套卷都得先把题目写进 `practice_session.questions` 才能开跑；无限模式没有上限，
//! 快照写多少都不对。所以这里反过来做：开局只洗一份**候选 id 队列**（线上 17,773 /
//! 28,665 个 id，一次查询拿完，约 1.4 s），每题再按 id 取整题（1 ms 级）。于是
//! `question_count` 老实写 0、`questions` 空数组，`cursor` 记「本轮出到第几题」。
//! 题目中途被删时按 id 取不到，跳过继续——队列本身不受影响（这也是不复用 SQL 游标的理由：
//! 4.0.1 没有 `ORDER BY rand()`，`array::remove` 又是按下标删，服务端做不了「随取随洗」）。
//!
//! # 抽到哪算哪
//! [`DrawQueue`] 一轮洗牌用完才重洗：一轮之内绝不重复，走完一轮才可能撞见同一题。
//! `count_hint`（`random 50`）只是本轮收尾提示，不是题量，见 [`RandomArgs::count_hint`]。
//!
//! # 含图题
//! 终端渲染不了图，默认用 `array::len(images) = 0` 排除（线上 10,892 题含图，占 38%）；
//! `-i` 才纳入。候选池按真实 `count()` 报数，不写死。
//!
//! # 中断
//! `q` 与 **EOF** 等价（Ctrl-C 会让 stdin 立刻返回 EOF）：两条路都写
//! `status='finished'` 再打总结，不留 `active` 的僵尸会话。

pub mod queue;
pub mod session;

use std::io::Write;

use anyhow::Result;
use shuati_core::model::Question;

use crate::db::QuestionFilter;
use crate::ui;

pub use queue::{shuffled, DrawQueue};
pub use session::{close, flow, prepare, record, RandomHandle};

const USAGE: &str = "用法：random [-i|--images] [--wrong|--new] [本轮题量]\
     （-i 纳入含图题；--wrong 只抽错题；--new 只抽没做过的；数字只是本轮收尾提示）";

// ============================================================
// 参数
// ============================================================

/// `random` 的参数
#[derive(Debug, Clone, PartialEq)]
pub struct RandomArgs {
    /// `-i` / `--images`：把含图题也纳入候选池
    pub include_images: bool,
    /// 本轮提示题量：出到第 N 题就收尾。`None` = 真的无限。
    /// 以**出题数**计（跳过也推进，与显示序号一致），不是已答数。
    pub count_hint: Option<usize>,
    /// 抽题范围：全部 / 只练没做过 / 只练错题
    pub filter: QuestionFilter,
}

/// 解析参数：`[-i|--images]` + 至多一个纯数字题量，其余一律报用法。
///
/// 数字出现两次时后者为准（`random 10 20` = `random 20`），不报错也不累加。
pub fn parse_args(args: &[String]) -> Result<RandomArgs, String> {
    let mut include_images = false;
    let mut count_hint: Option<usize> = None;
    let mut filter = QuestionFilter::All;
    for a in args {
        if let Some(f) = QuestionFilter::from_flag(a) {
            if filter != QuestionFilter::All {
                return Err("过滤只能选一个：--wrong 或 --new".to_string());
            }
            filter = f;
            continue;
        }
        match a.as_str() {
            "-i" | "--images" => include_images = true,
            // 未知开关：认不出来的东西不能静默吞掉，否则 `random -x` 会变成无限模式
            other if other.starts_with('-') => return Err(USAGE.to_string()),
            other => {
                let n: usize = other.parse().map_err(|_| USAGE.to_string())?;
                if n == 0 {
                    return Err("本轮题量至少 1 题；要真无限就别写数字".to_string());
                }
                count_hint = Some(n);
            }
        }
    }
    Ok(RandomArgs {
        include_images,
        count_hint,
        filter,
    })
}

// ============================================================
// 展示件
// ============================================================

/// 千分位（`17,773`）。`paper.rs` 里那份是私有实现，跨写域引用不划算，这里自带 8 行。
fn thousands(n: i64) -> String {
    let digits = n.abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    if n < 0 {
        format!("-{out}")
    } else {
        out
    }
}

/// 秒数 → `03:21`（不足 1 小时，分钟补零）或 `1:02:03`。负数按 0。
///
/// 分钟补零和 `paper::fmt_clock`（`3:21`）不同：无限模式的题头要写「已用 03:21」，
/// 定宽读起来不跳；总结行同一个函数，整轮口径一致。
fn fmt_clock(secs: i64) -> String {
    let total = secs.max(0);
    let (hours, minutes, seconds) = (total / 3600, (total % 3600) / 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

/// 开局一行：候选池真实题量 + 含图题口径 + 退出方式。
fn header_line(total: i64, include_images: bool, filter: QuestionFilter) -> String {
    let pool = if include_images {
        "含含图题"
    } else {
        "含图题已跳过"
    };
    let scope = match filter {
        QuestionFilter::All => "",
        QuestionFilter::New => " · 只抽没做过的",
        QuestionFilter::Wrong => " · 只抽错题",
    };
    format!(
        "全随机模式 · 可选 {} 题（{pool}{scope}）· 随时 q 结束",
        thousands(total)
    )
}

/// 每题平均耗时（秒）：按**逐题作答耗时之和**算，不含跳过与挂机时间。
fn avg_seconds(answer_ms: i64, answered: i64) -> f64 {
    if answered > 0 {
        answer_ms.max(0) as f64 / answered as f64 / 1000.0
    } else {
        0.0
    }
}

/// 收尾总结：`随机结束：答 N 题 / 对 M / 正确率 X% / 用时 mm:ss / 平均每题 S 秒`。
fn summary_line(answered: i64, correct: i64, elapsed_ms: i64, answer_ms: i64) -> String {
    format!(
        "随机结束：答 {answered} 题 / 对 {correct} / 正确率 {:.1}% / 用时 {} / 平均每题 {:.1} 秒",
        ui::pct(correct, answered),
        fmt_clock(elapsed_ms.max(0) / 1000),
        avg_seconds(answer_ms, answered),
    )
}

/// 题面：无限模式没有总数，`ui::show_question` 会打成 `[12/0]`（看着像 bug）。
///
/// 所以复用它渲染题干 / 选项，只把首行换成 `[第 12 题] 模块 · 单选 · 已用 03:21`：
/// 既不复制 `html_to_text` 的渲染逻辑，也不用改 `ui.rs`（那是别人的写域）。
fn show_question_infinite<W: Write>(
    out: &mut W,
    shown: usize,
    elapsed_secs: i64,
    q: &Question,
) -> std::io::Result<()> {
    // 无限模式没有总数：`total = 0` 时 ui 只打「第 N 题」，不会出现 `/0`
    ui::show_question(
        out,
        shown,
        0,
        q,
        &format!("已用 {}", fmt_clock(elapsed_secs)),
    )
}

// ============================================================
// 测试
// ============================================================

#[cfg(test)]
mod tests {
    use super::*;
    use shuati_core::model::{Question, QuestionOption};

    fn q(stem: &str) -> Question {
        Question {
            id: None,
            module: "常识判断".into(),
            qtype: "single".into(),
            stem: stem.into(),
            options: vec![QuestionOption {
                key: "A".into(),
                text: "甲".into(),
            }],
            answer: vec!["A".into()],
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

    // ---------------- 参数 ----------------

    #[test]
    fn parse_args_defaults_to_truly_infinite_without_images() {
        assert_eq!(
            parse_args(&[]),
            Ok(RandomArgs {
                include_images: false,
                count_hint: None,
                filter: QuestionFilter::All
            })
        );
    }

    #[test]
    fn parse_args_reads_flag_and_count_in_any_order() {
        let long = RandomArgs {
            include_images: true,
            count_hint: Some(50),
            filter: QuestionFilter::All,
        };
        assert_eq!(parse_args(&["-i".into(), "50".into()]), Ok(long.clone()));
        assert_eq!(parse_args(&["50".into(), "--images".into()]), Ok(long));
        assert_eq!(
            parse_args(&["7".into()]),
            Ok(RandomArgs {
                include_images: false,
                count_hint: Some(7),
                filter: QuestionFilter::All
            })
        );
    }

    #[test]
    fn parse_args_last_count_wins() {
        assert_eq!(
            parse_args(&["10".into(), "20".into()]),
            Ok(RandomArgs {
                include_images: false,
                count_hint: Some(20),
                filter: QuestionFilter::All
            })
        );
    }

    #[test]
    fn parse_args_reads_filter_flags() {
        assert_eq!(
            parse_args(&["--wrong".into()]),
            Ok(RandomArgs {
                include_images: false,
                count_hint: None,
                filter: QuestionFilter::Wrong
            })
        );
        assert_eq!(
            parse_args(&["-n".into(), "5".into()]),
            Ok(RandomArgs {
                include_images: false,
                count_hint: Some(5),
                filter: QuestionFilter::New
            })
        );
        // 两个过滤同时给：报错（别静默忽略其中一个）
        assert!(parse_args(&["--wrong".into(), "--new".into()]).is_err());
    }

    #[test]
    fn parse_args_rejects_unknown_input() {
        for bad in [
            vec!["-x".to_string()],
            vec!["--image".to_string()],
            vec!["abc".to_string()],
            vec!["1.5".to_string()],
            vec!["-1".to_string()],
        ] {
            assert!(parse_args(&bad).is_err(), "{bad:?} 应报用法");
        }
        // 0 题是自相矛盾的：真的无限就别写数字
        let zero = parse_args(&["0".to_string()]).expect_err("0 应报错");
        assert!(zero.contains("至少 1 题"), "{zero}");
    }

    // ---------------- 展示件 ----------------

    #[test]
    fn thousands_groups_by_three() {
        assert_eq!(thousands(17_773), "17,773");
        assert_eq!(thousands(28_665), "28,665");
        assert_eq!(thousands(1_000), "1,000");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(0), "0");
    }

    #[test]
    fn header_line_reports_each_image_policy() {
        assert_eq!(
            header_line(17_773, false, QuestionFilter::All),
            "全随机模式 · 可选 17,773 题（含图题已跳过）· 随时 q 结束"
        );
        assert_eq!(
            header_line(28_665, true, QuestionFilter::All),
            "全随机模式 · 可选 28,665 题（含含图题）· 随时 q 结束"
        );
    }

    #[test]
    fn fmt_clock_pads_minutes_and_handles_hours() {
        assert_eq!(fmt_clock(0), "00:00");
        assert_eq!(fmt_clock(201), "03:21");
        assert_eq!(fmt_clock(3_661), "1:01:01");
        assert_eq!(fmt_clock(-5), "00:00");
    }

    #[test]
    fn summary_line_reports_counts_rate_clock_and_average() {
        // 4 题 3 对：75.0%；用时 201 s → 03:21；逐题累计 42 s / 4 = 10.5 s
        assert_eq!(
            summary_line(4, 3, 201_000, 42_000),
            "随机结束：答 4 题 / 对 3 / 正确率 75.0% / 用时 03:21 / 平均每题 10.5 秒"
        );
        // 一题没答也不能除零
        assert_eq!(
            summary_line(0, 0, 0, 0),
            "随机结束：答 0 题 / 对 0 / 正确率 0.0% / 用时 00:00 / 平均每题 0.0 秒"
        );
    }

    #[test]
    fn question_header_replaces_the_useless_zero_total() {
        let mut buf: Vec<u8> = Vec::new();
        show_question_infinite(&mut buf, 12, 201, &q("<p>题干</p>")).expect("渲染题面");
        let text = String::from_utf8(buf).expect("输出是 UTF-8");
        assert!(text.contains("第 12 题"), "{text}");
        assert!(text.contains("已用 03:21"), "{text}");
        assert!(text.contains("[单选]"), "{text}");
        assert!(text.contains("题干"), "{text}");
        assert!(text.contains("  A 甲"), "{text}");
        assert!(!text.contains("/0"), "无限模式不该出现 /0：{text}");
    }
}
