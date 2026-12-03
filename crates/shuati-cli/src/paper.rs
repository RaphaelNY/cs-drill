//! M4 套卷：把题库 `question.sources` 聚合成 `exam_paper`，并提供卷列表、套卷答题
//! （计时 / 逐题 / 交卷报告）与断点续刷。
//!
//! ## 套卷从哪来
//!
//! 题库是唯一事实来源。每题的 `sources[]` 里每一项是 `(year, region, paper, seq)`，
//! `papers build` 一次全量取 `question`，在本地按 `(year, region, paper)` 归卷；卷内按
//! `seq` 升序、同 `seq` 按题目 key 字典序排定题序（材料分析题的兄弟题共用 seq 区间，
//! 必须靠 key 兜底才能稳定）。一题可属多卷：它的每个 source 各自归到对应卷；同一卷里
//! 同一题重复出现时只保留最靠前的那一次（见 [`order_questions`]）。
//!
//! ## content_hash 为什么用 FNV-1a
//!
//! 卷的记录 id 由内容哈希派生（`exam_paper:⟨hash⟩`），`papers build` 就是 UPSERT 同一批
//! id，天然幂等，不需要额外自增键或"先查后插"的竞态窗口。FNV-1a 64 位只做一次异或一次
//! 乘法，结果跨平台、跨编译器版本稳定；`DefaultHasher` 之类的标准库哈希明确不保证跨版本
//! 稳定，当持久化 record id 会自己把自己弄丢。输出 16 位小写 hex，可直接当 record key。
//! 它只用于内容指纹，不用于任何安全用途。哈希覆盖 `year|region|title|题目 key 序列`：
//! 语义相同的卷得到同一个 id，题序变化则会得到新 id（旧记录不删，属于内容表重建的自然结果）。
//!
//! ## 为什么答对不进复习调度
//!
//! 套卷考的是整卷节奏下的连续作答，答对是预期结果；把 130 题的连对全灌进 SM-2 会把复习队列
//! 淹没，而复习的输入应该是"一次真实的判断错误"。所以套卷只在答错时调用
//! [`crate::review::on_practice_answer`]（`correct=false`），答对不写 `review_item`。
//! 这是刻意的非对称产品决定，不是漏写；`attempt` 仍然全量落库，套卷统计不依赖 `review_item`。
//!
//! ## 断点续刷
//!
//! 会话的题目队列以快照形式存在 `practice_session.questions`，`cursor` 是"下一题下标"；
//! 每答一题、每跳一题都把 `cursor`（连同计数与累计耗时）写回库，所以 `q` 退出后会话仍是
//! `active`，`resume` 从 `cursor` 接着答，前面答过的题不会重答。`q` 之外的 EOF（管道关闭、
//! Ctrl-D）等价于 `q`。`active` 会话里非 `mode='paper'` 的（练习 / 复习）在 `resume` 列表里
//! 直接跳过，只统计条数，因为它们的续刷入口不属于本模块。
//!
//! `elapsed_ms` 是各题作答耗时的**累计**（跨 resume 保留），不是 `now - started_at`：
//! 隔天续刷时后者会算出十几个小时，对"比建议时长快/慢"没有意义。
//!
//! ## 4.0.1 方言注意
//!
//! - 记录 id 的派生用 `type::record(table, key)`；`type::thing` 在 4.0.1 是**解析错误**。
//! - `SET ... created_at ??= time::now()` 不支持（解析错误），改写成
//!   `created_at = created_at ?? time::now()`。
//! - 会话内 `seq` 用卷内 1 起的题号，与展示的"第 N 题"一致。
//!
//! ## 文件组织
//!
//! 本文件只放四段共享的纯逻辑（建议时长 / 时钟 / 千分位 / 截断 / 配速语）、
//! 作答与报告共用的 `PaperSession`，以及子模块声明；实现按「聚合 → 列表 → 作答 → 报告」切开：
//!
//! - [`generate`]：从题库聚合出套卷并幂等 UPSERT（`papers build`）
//! - [`list`]：卷列表、关键词匹配、序号解析、表格屏取数
//! - [`session`]：开卷 / 续卷、逐题作答、断点保存、交卷后的错题重练
//! - [`report`]：交卷报告、逐模块统计、错题复盘渲染
//!
//! 公开路径不变：`crate::paper::start_flow` 之类仍从这里 `pub use` 出去。

pub mod generate;
pub mod list;
pub mod report;
pub mod session;

pub use generate::{content_hash, fnv1a64_hex, generate_flow, order_questions, PaperSpec};
pub use list::{list_flow, paper_rows, PaperRow};
pub use session::{
    finish, prepare, record_answer, resume_flow, resume_latest, review_flow, save_progress,
    start_flow, PaperHandle,
};

// ============================================================
// 作答与交卷报告共用的会话状态
// ============================================================

/// 一次套卷作答的运行态（起卷与续刷共用）。
#[derive(Debug, Clone)]
struct PaperSession {
    id: RecordId,
    paper: Option<RecordId>,
    title: String,
    duration: i64,
    questions: Vec<RecordId>,
    cursor: usize,
    answered: i64,
    correct: i64,
    elapsed_ms: i64,
}

// ============================================================
// 共享纯逻辑（无 DB，必须可单测）
// ============================================================

/// 建议时长的锚点：行测 130 题 / 120 分钟。
const ANCHOR_QUESTIONS: f64 = 130.0;
const ANCHOR_MINUTES: f64 = 120.0;
/// 建议时长的钳位区间（分钟）。
const DURATION_LO: i64 = 60;
const DURATION_HI: i64 = 180;

/// 建议时长（分钟）：`round(题量 × 120 / 130)`，钳在 `[60, 180]`。
///
/// 锚点是行测"130 题 / 120 分钟"。题量极少时下限 60，题量爆炸时上限 180，
/// 避免 1 题 1 分钟或 300 题 4 小时的荒谬读数。
pub fn duration_min(question_count: i64) -> i64 {
    let count = question_count.max(0) as f64;
    let minutes = (count * ANCHOR_MINUTES / ANCHOR_QUESTIONS).round() as i64;
    minutes.clamp(DURATION_LO, DURATION_HI)
}

/// 秒数格式化为 `12:34`（不足 1 小时）或 `1:02:03`（过了 1 小时）。负数按 0 处理。
pub fn fmt_clock(secs: i64) -> String {
    let total = secs.max(0);
    let (hours, minutes, seconds) = (total / 3600, (total % 3600) / 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// 千分位（报告里的 28,665）。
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

/// 按字符截断（不切断中文），超长补省略号。
fn preview_chars(s: &str, max: usize) -> String {
    let text = s.trim();
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}…")
}

/// 与建议时长的对比语（`比建议时长快/慢 X 分钟`）。
fn pace_note(suggested_min: i64, elapsed_ms: i64) -> String {
    let used_min = (elapsed_ms.max(0) + 30_000) / 60_000;
    match suggested_min - used_min {
        diff if diff > 0 => format!("比建议时长快 {diff} 分钟"),
        0 => "与建议时长持平".to_string(),
        diff => format!("比建议时长慢 {} 分钟", -diff),
    }
}

// ============================================================
// 单测
// ============================================================

#[cfg(test)]
mod tests;
