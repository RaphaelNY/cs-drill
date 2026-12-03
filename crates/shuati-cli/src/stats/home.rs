//! 全屏首页（`shuati` 无参数进入）：[`HomeData`] 与并发取数的 [`home_data`]。
//!
//! 与 `stats` 面板同一套取数口径（复用 [`super::fetch`] 的 `*_on`），区别是并发取数、
//! 只返回数据结构、不写任何字节。

use super::aggregate::{
    last_days, local_day_start_utc, local_today, module_stats, streak_of, top_module, window_stats,
    ReviewPanel,
};
use super::fetch::{
    fetch_attempts_on, fetch_image_counts_on, fetch_modules_on, fetch_resume_on,
    fetch_review_rows_on,
};
use super::FETCH_DAYS;

use crate::db::Db;
use crate::ui;
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use surrealdb::types::{Datetime, RecordId};

/// 首页一屏需要的全部数据。字段单位统一是「条 / 题 / 天 / 毫秒」，渲染层只管排版。
#[derive(Debug, Clone, Default)]
pub struct HomeData {
    /// 题库：总题量、模块数、含图题量
    pub bank_total: i64,
    pub module_count: usize,
    pub image_total: i64,
    /// 近 24 小时
    pub today_answered: i64,
    pub today_correct: i64,
    /// 近 7 日
    pub week_answered: i64,
    pub week_correct: i64,
    /// 复习：到期条目，以及其中「今天零点前就已过期」的条数
    pub due: i64,
    pub overdue: i64,
    /// 错题本：条数 + 最集中的模块（题数并列时取模块名字典序最小）
    pub wrong_total: i64,
    pub wrong_top: Option<(String, i64)>,
    /// 连续刷题天数
    pub streak: i64,
    /// 模块明细（题量 + 近 30 日作答与正确数），顺序沿用 `module_counts()` 的 ORDER BY
    pub modules: Vec<ModuleStat>,
    /// 近 7 个自然日题量（旧 → 新，最后一条是今天）
    pub week_days: Vec<DayCount>,
    /// 最近一条可续的套卷会话
    pub resume: Option<ResumeInfo>,
    /// 本屏取数耗时
    pub elapsed_ms: u64,
}

/// 一个模块的首页明细。
#[derive(Debug, Clone, Default)]
pub struct ModuleStat {
    pub module: String,
    pub total: i64,
    /// 近 [`super::MODULE_WINDOW_DAYS`] 日的作答 / 正确数
    pub answered: i64,
    pub correct: i64,
}

/// 近 7 日里的一天。
#[derive(Debug, Clone, Default)]
pub struct DayCount {
    pub label: String,
    pub count: i64,
}

/// 可续的套卷会话（`resume` 命令看到的第一条）。
#[derive(Debug, Clone, Default)]
pub struct ResumeInfo {
    pub title: String,
    pub cursor: i64,
    pub total: i64,
    pub elapsed_secs: u64,
}

impl HomeData {
    /// 近 24 小时正确率（0–100）；没作答时给 0。
    pub fn today_pct(&self) -> f64 {
        ui::pct(self.today_correct, self.today_answered)
    }

    /// 近 7 日正确率（0–100）；没作答时给 0。
    pub fn week_pct(&self) -> f64 {
        ui::pct(self.week_correct, self.week_answered)
    }
}

/// 取一屏首页数据：并发发出所有查询，聚合留给本地。
///
/// 与 [`super::flow`] 同一套取数口径（复用同一个 `fetch_*_on`），区别只在于这里是
/// **并发** 且只返回数据结构，不写任何字节。
pub async fn home_data(db: &Db) -> Result<HomeData> {
    let started = std::time::Instant::now();
    let now = Utc::now();
    let since = Datetime::from(now - Duration::days(FETCH_DAYS));
    let client = db.client();

    let (bank, attempts, reviews, images, resume) = tokio::join!(
        db.module_counts(),
        fetch_attempts_on(client, since),
        fetch_review_rows_on(client),
        fetch_image_counts_on(client),
        fetch_resume_on(client),
    );

    let bank = bank.context("读取模块题量失败")?;
    let attempts = attempts?;
    let reviews = reviews?;
    let images = images?;
    let resume = resume?;

    let stats = window_stats(&attempts, now);
    let panel = ReviewPanel::from_rows(&reviews, now);

    // 两步法补模块：作答过的题 + 错题本的题合成一次查询（与 `flow_on` 同法）。
    let mut question_ids = stats.week_questions.clone();
    question_ids.extend(panel.wrong_questions.iter().cloned());
    let modules = fetch_modules_on(client, &question_ids).await?;

    let mut all_attempt_ids: Vec<RecordId> = attempts.iter().map(|a| a.question.clone()).collect();
    all_attempt_ids.extend(panel.wrong_questions.iter().cloned());
    let all_modules = fetch_modules_on(client, &all_attempt_ids).await?;

    let cutoff = local_day_start_utc(now);
    let overdue = reviews
        .iter()
        .filter(|row| row.state != "graduated" && row.state != "suspended")
        .filter(|row| {
            let due_at: DateTime<Utc> = row.due_at.into();
            due_at < cutoff
        })
        .count() as i64;

    let bank_total = bank.iter().map(|m| m.total).sum();
    let wrong_top = top_module(&panel.wrong_questions, &modules);

    Ok(HomeData {
        bank_total,
        module_count: bank.len(),
        image_total: images.with_images,
        today_answered: stats.day_total,
        today_correct: stats.day_right,
        week_answered: stats.week_total,
        week_correct: stats.week_right,
        due: panel.due,
        overdue,
        wrong_total: panel.wrong_questions.len() as i64,
        wrong_top,
        streak: streak_of(&attempts, &local_today()),
        modules: module_stats(&bank, &attempts, &all_modules, now),
        week_days: last_days(&attempts, now, 7),
        resume,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}
