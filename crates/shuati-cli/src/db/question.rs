//! 题库查询：题量 / 今日汇总 / 抽题过滤 / 错题本与到期复习队列。

use super::schema::{Db, ModuleCount, ReviewEntry, TodayStat};
use anyhow::Result;
use shuati_core::model::Question;
use surrealdb::types::{Datetime, RecordId};

/// 练习/随机抽题的过滤范围
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionFilter {
    /// 不额外过滤（练习模式会"先新后旧"）
    All,
    /// 只取没做过的题
    New,
    /// 只取错题本里的题（`review_item.wrong_count > 0`）
    Wrong,
}

impl QuestionFilter {
    /// 从命令行开关解析：`--wrong` / `--new`，其余返回 None
    pub fn from_flag(arg: &str) -> Option<Self> {
        match arg {
            "--wrong" | "-w" => Some(QuestionFilter::Wrong),
            "--new" | "-n" => Some(QuestionFilter::New),
            _ => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            QuestionFilter::All => "全部",
            QuestionFilter::New => "没做过",
            QuestionFilter::Wrong => "错题",
        }
    }
}

impl Db {
    /// 各模块题量
    pub async fn module_counts(&self) -> Result<Vec<ModuleCount>> {
        let rows: Vec<ModuleCount> = self
            .inner
            .query("SELECT module, count() AS total FROM question GROUP BY module ORDER BY module")
            .await?
            .take(0)?;
        Ok(rows)
    }

    /// 今日作答汇总（day_start 为本日零点）
    pub async fn today_stat(&self, day_start: Datetime) -> Result<TodayStat> {
        let mut res = self
            .inner
            .query(
                "SELECT count() AS total, count(correct = true) AS right \
                 FROM attempt WHERE answered_at >= $t GROUP ALL",
            )
            .bind(("t", day_start))
            .await?;
        let rows: Vec<TodayStat> = res.take(0)?;
        Ok(rows.into_iter().next().unwrap_or(TodayStat {
            total: 0,
            right: 0,
        }))
    }

    /// 抽题：优先未做过的题；不足 n 时用做过的补齐。本地按 weight 加权不放回。
    /// 抽题。`module` 为 `None` 表示跨模块（`practice all`）。
    ///
    /// - [`QuestionFilter::All`]：先取该范围内**没做过**的题，不够再用做过的补（原有行为）
    /// - [`QuestionFilter::New`]：只取没做过的
    /// - [`QuestionFilter::Wrong`]：只取错题本里的（`review_item.wrong_count > 0`）
    pub async fn pick_questions(
        &self,
        module: Option<&str>,
        n: usize,
        filter: QuestionFilter,
        rand: impl FnMut() -> f64,
    ) -> Result<Vec<Question>> {
        // 注意 ORDER BY 必须在 LIMIT 之前拼进去（写反了在 4.0.1 上直接语法错误）
        let fetch = |extra: &str, order: &str| -> String {
            let module_cond = if module.is_some() { " AND module = $m" } else { "" };
            format!("SELECT * FROM question WHERE true{module_cond}{extra}{order} LIMIT $n")
        };

        let mut qs: Vec<Question>;
        match filter {
            QuestionFilter::New => {
                let sql = fetch(" AND id NOT IN (SELECT VALUE question FROM attempt)", "");
                qs = self.query_module(&sql, module, (n * 3) as i64).await?;
            }
            QuestionFilter::Wrong => {
                let sql = fetch(
                    " AND id IN (SELECT VALUE question FROM review_item WHERE wrong_count > 0)",
                    "",
                );
                qs = self.query_module(&sql, module, (n * 3) as i64).await?;
            }
            QuestionFilter::All => {
                let fresh_sql = fetch(
                    " AND id NOT IN (SELECT VALUE question FROM attempt)",
                    " ORDER BY weight DESC",
                );
                qs = self
                    .query_module(&fresh_sql, module, (n * 3) as i64)
                    .await?;
                if qs.len() < n {
                    let done_sql = fetch(" AND id IN (SELECT VALUE question FROM attempt)", "");
                    let done = self
                        .query_module(&done_sql, module, (n * 3) as i64)
                        .await?;
                    qs.extend(done);
                }
            }
        }

        let weights: Vec<u32> = qs.iter().map(|q| q.weight.max(0) as u32).collect();
        let picks = crate::domain::pick_weighted(n, &weights, rand);
        Ok(picks.into_iter().map(|i| qs[i].clone()).collect())
    }

    /// 内部：带可选模块条件的取题
    async fn query_module(
        &self,
        sql: &str,
        module: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Question>> {
        let mut q = self.inner.query(sql).bind(("n", limit));
        if let Some(m) = module {
            q = q.bind(("m", m.to_string()));
        }
        Ok(q.await?.take(0)?)
    }

    /// 错题本：按错误次数降序
    pub async fn wrongbook(&self, limit: usize) -> Result<Vec<ReviewEntry>> {
        let rows: Vec<ReviewEntry> = self
            .inner
            .query(
                "SELECT question, wrong_count, due_at, state FROM review_item \
                 WHERE wrong_count > 0 AND state != 'suspended' \
                 ORDER BY wrong_count DESC LIMIT $l",
            )
            .bind(("l", limit as i64))
            .await?
            .take(0)?;
        Ok(rows)
    }

    /// 到期复习队列（M3 只读列表）
    pub async fn due_reviews(&self) -> Result<Vec<ReviewEntry>> {
        let rows: Vec<ReviewEntry> = self
            .inner
            .query(
                "SELECT question, wrong_count, due_at, state FROM review_item \
                 WHERE state != 'graduated' AND state != 'suspended' \
                 AND due_at <= time::now() ORDER BY due_at LIMIT 50",
            )
            .await?
            .take(0)?;
        Ok(rows)
    }

    /// 按 id 取完整题目（展示用）
    pub async fn question(&self, id: &RecordId) -> Result<Option<Question>> {
        Ok(self.inner.select(id.clone()).await?)
    }
}
