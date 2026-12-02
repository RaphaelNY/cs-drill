//! 线上库薄层：连接、抽题、写 attempt/session/review_item、统计。遵循 migrations/shuati/0002 的 v2 schema。

use crate::config::AuthMode;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use shuati_core::model::Question;
use surrealdb::engine::any::Any;
use surrealdb::opt::auth::{Database, Record, Root};
use surrealdb::types::{Datetime, RecordId, RecordIdKey, SurrealValue};
use surrealdb::Surreal;

pub struct Db {
    inner: Surreal<Any>,
}

#[derive(Debug, Clone, Serialize, Deserialize, SurrealValue)]
pub struct ModuleCount {
    pub module: String,
    pub total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, SurrealValue)]
pub struct TodayStat {
    pub total: i64,
    pub right: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, SurrealValue)]
pub struct ReviewEntry {
    pub question: RecordId,
    pub wrong_count: i64,
    pub due_at: Datetime,
    pub state: String,
}

/// 连库并按 `mode` 选择认证通道。
///
/// root 账号走 [`Root`]；`DEFINE USER … ON DATABASE` 建的受限账号（ROLES VIEWER）
/// 必须走 [`Database`]——拿 database 用户去 `signin(Root)` 会直接报
/// "There was a problem with authentication"。
/// record access 的登录参数（SIGNIN/SIGNUP 子句里用 `$username` / `$password`）
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, SurrealValue)]
pub struct RecordParams {
    pub username: String,
    pub password: String,
}

pub async fn connect(
    url: &str,
    ns: &str,
    db_name: &str,
    user: &str,
    pass: &str,
    mode: AuthMode,
    access: &str,
) -> Result<Db> {
    let inner = surrealdb::engine::any::connect(url)
        .await
        .with_context(|| format!("连接 {url} 失败"))?;
    match mode {
        AuthMode::Root => {
            inner
                .signin(Root {
                    username: user.into(),
                    password: pass.into(),
                })
                .await
                .context("root 认证失败（检查 SHUATI_DB_USER / SHUATI_DB_PASS）")?;
        }
        AuthMode::Record => {
            inner
                .signin(Record {
                    namespace: ns.into(),
                    database: db_name.into(),
                    access: access.into(),
                    params: RecordParams {
                        username: user.into(),
                        password: pass.into(),
                    },
                })
                .await
                .context(
                    "record 账号登录失败（检查用户名/密码；多用户模式需要先 root 跑 \
                     `shuati migrate` 应用 0004，再用 shuati register 注册）",
                )?;
        }
        AuthMode::Database => {
            inner
                .signin(Database {
                    namespace: ns.into(),
                    database: db_name.into(),
                    username: user.into(),
                    password: pass.into(),
                })
                .await
                .context(
                    "受限账号认证失败（SHUATI_DB_AUTH=database 时账号必须是 \
                     `DEFINE USER … ON DATABASE` 建的；root 账号请把 SHUATI_DB_AUTH 设成 root）",
                )?;
        }
    }
    inner.use_ns(ns).use_db(db_name).await?;
    Ok(Db { inner })
}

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

/// 启动收尾的结果：关掉了几个上次进程遗留的会话
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StaleReport {
    /// 被收尾的会话数
    pub closed: usize,
    /// 每个会话的一句摘要（`review · 复习 · 3 题`），给启动提示用
    pub detail: Vec<String>,
}

impl StaleReport {
    pub fn is_empty(&self) -> bool {
        self.closed == 0
    }
}

/// 一次作答聚合（按会话重算计数用）
#[derive(Debug, surrealdb::types::SurrealValue)]
struct SessionTally {
    answered: i64,
    correct: i64,
    ms: Option<i64>,
}

/// 启动时收尾：把上次进程遗留的 `active` 会话关掉。
///
/// # 为什么需要
/// Ctrl-C / 断电 / `kill -9` 时进程来不及回写，会话会永远停在 `status='active'`：
/// 计数是 0、`finished_at` 是空，`stats` 和 `sync` 的体检都会把它们当成"进行中"。
/// 进程内能优雅收尾的路径（`q` / EOF / Ctrl-C 第一次）已经各自回写了，这里只兜底硬中断。
///
/// # 边界
/// - 只碰**本设备**（`device_id = $d`）的会话：别的设备可能正在另一台机器上真跑着。
/// - 不碰 `paper`：套卷靠 `cursor` 落库就能续刷，收掉它等于毁掉进度。
/// - 只碰闲置超过 `stale_minutes` 的：避免误伤同时在跑的第二个终端。
/// - 计数按 `attempt` 表现算（不信任会话上的旧值），状态记 `abandoned`。
pub async fn close_stale_sessions(
    db: &Db,
    device_id: &str,
    stale_minutes: i64,
) -> Result<StaleReport> {
    #[derive(Debug, surrealdb::types::SurrealValue)]
    struct Row {
        id: RecordId,
        mode: String,
        title: Option<String>,
    }

    let cutoff = Datetime::from(
        chrono::Utc::now()
            - chrono::Duration::try_minutes(stale_minutes.max(1)).expect("分钟数合法"),
    );
    let rows: Vec<Row> = db
        .client()
        .query(
            "SELECT id, mode, title FROM practice_session \
             WHERE status = 'active' AND mode != 'paper' \
               AND device_id = $d AND updated_at < $cutoff",
        )
        .bind(("d", device_id.to_string()))
        .bind(("cutoff", cutoff))
        .await?
        .take(0)?;

    let mut report = StaleReport::default();
    for row in rows {
        let tally: Vec<SessionTally> = db
            .client()
            .query(
                "SELECT count() AS answered, count(correct = true) AS correct, \
                        math::sum(elapsed_ms) AS ms \
                 FROM attempt WHERE session = $s GROUP ALL",
            )
            .bind(("s", row.id.clone()))
            .await?
            .take(0)?;
        let tally = tally.into_iter().next().unwrap_or(SessionTally {
            answered: 0,
            correct: 0,
            ms: None,
        });
        db.client()
            .query(
                "UPDATE $s SET status = 'abandoned', answered_count = $a, \
                    correct_count = $c, elapsed_ms = $ms, finished_at = time::now(), \
                    updated_at = time::now()",
            )
            .bind(("s", row.id.clone()))
            .bind(("a", tally.answered))
            .bind(("c", tally.correct))
            .bind(("ms", tally.ms.unwrap_or(0)))
            .await?
            .check()?;
        report.closed += 1;
        report.detail.push(format!(
            "{} · {} · {} 题",
            row.mode,
            row.title.unwrap_or_else(|| "未命名".into()),
            tally.answered
        ));
    }
    Ok(report)
}

/// record access 注册：成功后库里多一条 `user`（口令是 argon2 哈希）。
///
/// 只连库、不留连接：注册完立刻断开，随后由调用方用 [`connect`] 登录。
pub async fn signup(
    url: &str,
    ns: &str,
    db_name: &str,
    access: &str,
    username: &str,
    password: &str,
) -> Result<()> {
    let inner = surrealdb::engine::any::connect(url)
        .await
        .with_context(|| format!("连接 {url} 失败"))?;
    inner
        .signup(Record {
            namespace: ns.into(),
            database: db_name.into(),
            access: access.into(),
            params: RecordParams {
                username: username.into(),
                password: password.into(),
            },
        })
        .await
        .context("注册失败（用户名可能已存在；确认 0004 迁移已应用）")?;
    Ok(())
}

pub fn now() -> Datetime {
    chrono::Utc::now().into()
}

/// 明天此刻（错题 1 天后到期）
pub fn tomorrow() -> Datetime {
    use chrono::Duration;
    (chrono::Utc::now() + Duration::try_days(1).expect("1 天时长合法")).into()
}

/// RecordId 的确定性字符串键：`question:abc`（用于 review_item 派生 id）
pub fn rid_key(r: &RecordId) -> String {
    let key = match &r.key {
        RecordIdKey::String(s) => s.clone(),
        RecordIdKey::Number(n) => n.to_string(),
        RecordIdKey::Uuid(u) => u.to_string(),
        other => format!("{other:?}"),
    };
    format!("{}:{}", r.table, key)
}

impl Db {
    /// 测试用：把裸连接包成 `Db`（生产路径只有 [`connect`]）。
    #[cfg(test)]
    pub(crate) fn from_client(inner: Surreal<Any>) -> Self {
        Db { inner }
    }

    /// 原始连接：功能模块（review / paper / sync）在自己的文件里发查询时使用。
    /// 写操作必须遵守 `migrations/shuati/0002_m2_m3_m4.surql` 的字段与类型约束。
    pub(crate) fn client(&self) -> &Surreal<Any> {
        &self.inner
    }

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

    /// 创建练习会话，返回会话 id 与题目 id 列表
    pub async fn create_session(
        &self,
        title: &str,
        module: Option<&str>,
        mode: &str,
        questions: &[Question],
        device_id: &str,
    ) -> Result<RecordId> {
        let qids: Vec<RecordId> = questions.iter().filter_map(|q| q.id.clone()).collect();
        let created: Option<RecordId> = self
            .inner
            .query(
                "CREATE practice_session CONTENT {
                    mode: $mode, status: 'active', title: $title,
                    module: $m, order_mode: 'random', weighted: true,
                    question_count: $n, questions: $qs, cursor: 0,
                    answered_count: 0, correct_count: 0,
                    started_at: time::now(), elapsed_ms: 0,
                    device_id: $d, owner: $auth.id,
                    created_at: time::now(), updated_at: time::now()
                }",
            )
            .bind(("mode", mode.to_string()))
            .bind(("title", title.to_string()))
            .bind(("m", module.map(|m| m.to_string())))
            .bind(("n", questions.len() as i64))
            .bind(("qs", qids))
            .bind(("d", device_id.to_string()))
            .await?
            .take(0)?;
        created.context("创建会话失败：无 id 返回")
    }

    /// 记录一题作答
    #[allow(clippy::too_many_arguments)] // 一次作答的字段就是这么多，拆参数结构体反而绕
    pub async fn record_attempt(
        &self,
        session: &RecordId,
        question: &RecordId,
        seq: usize,
        chosen: &[String],
        correct: bool,
        elapsed_ms: u64,
        device_id: &str,
    ) -> Result<()> {
        self.inner
            .query(
                "CREATE attempt CONTENT {
                    question: $q, session: $s, mode: 'practice',
                    seq: $seq, chosen: $c, correct: $ok,
                    elapsed_ms: $ms, answered_at: time::now(),
                    device_id: $d, owner: $auth.id,
                    created_at: time::now(), updated_at: time::now()
                }",
            )
            .bind(("q", question.clone()))
            .bind(("s", session.clone()))
            .bind(("seq", seq as i64))
            .bind(("c", chosen.to_vec()))
            .bind(("ok", correct))
            .bind(("ms", elapsed_ms as i64))
            .bind(("d", device_id.to_string()))
            .await?
            .check()?;
        Ok(())
    }

    // 复习调度不再走这里：`review::on_practice_answer` 负责按 SM-2 更新 review_item。
    // 旧的 mark_wrong 已删除——它用了 4.0.1 不存在的 `type::thing` 与 `??=`，
    // 且会把 ease 重置成 2.5，语义与 M3 的四档调度冲突。

    /// 结束/放弃会话，回填计数
    pub async fn finish_session(
        &self,
        session: &RecordId,
        status: &str,
        answered: usize,
        correct: usize,
    ) -> Result<()> {
        self.inner
            .query(
                "UPDATE $s SET status = $st, answered_count = $a,
                    correct_count = $c, finished_at = time::now(),
                    updated_at = time::now()",
            )
            .bind(("s", session.clone()))
            .bind(("st", status.to_string()))
            .bind(("a", answered as i64))
            .bind(("c", correct as i64))
            .await?
            .check()?;
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use surrealdb::engine::any::Any;
    use surrealdb::Surreal;

    const MIGRATION_V2: &str = include_str!("../../../migrations/shuati/0002_m2_m3_m4.surql");

    async fn mem_db() -> Db {
        let client = surrealdb::engine::any::connect("mem://")
            .await
            .expect("内存库可用");
        client
            .use_ns("shuati")
            .use_db("db_test")
            .await
            .expect("命名空间可用");
        shuati_core::db::migrate(&client)
            .await
            .expect("v1 基线失败");
        client
            .query(MIGRATION_V2)
            .await
            .expect("v2 失败")
            .check()
            .expect("v2 无错误");
        Db { inner: client as Surreal<Any> }
    }

    /// 建一个会话；`age_min` 决定 `updated_at` 有多旧
    async fn seed_session(
        db: &Db,
        key: &str,
        mode: &str,
        status: &str,
        device: Option<&str>,
        age_min: i64,
    ) -> RecordId {
        let created = Datetime::from(chrono::Utc::now() - chrono::Duration::try_days(2).unwrap());
        let updated = Datetime::from(
            chrono::Utc::now() - chrono::Duration::try_minutes(age_min).unwrap(),
        );
        db.client()
            .query(
                "CREATE type::record('practice_session', $key) CONTENT { \
                    mode: $mode, status: $status, title: $title, module: NONE, paper: NONE, \
                    order_mode: 'random', weighted: false, question_count: 0, questions: [], \
                    cursor: 0, answered_count: 0, correct_count: 0, \
                    started_at: $created, finished_at: NONE, elapsed_ms: 0, \
                    device_id: $device, created_at: $created, updated_at: $updated }",
            )
            .bind(("key", key.to_string()))
            .bind(("mode", mode.to_string()))
            .bind(("status", status.to_string()))
            .bind(("title", format!("{mode} 会话")))
            .bind(("created", created))
            .bind(("device", device.map(|d| d.to_string())))
            .bind(("updated", updated))
            .await
            .expect("建会话失败")
            .check()
            .expect("建会话无错误");
        RecordId::new("practice_session", key.to_string())
    }

    async fn seed_attempt(db: &Db, session: &RecordId, key: &str, correct: bool, ms: i64) {
        db.client()
            .query(
                "CREATE type::record('attempt', $key) CONTENT { \
                    question: question:q1, session: $s, mode: 'practice', seq: 0, chosen: ['A'], \
                    correct: $ok, elapsed_ms: $ms, answered_at: time::now(), \
                    device_id: 'me', created_at: time::now(), updated_at: time::now() }",
            )
            .bind(("key", key.to_string()))
            .bind(("s", session.clone()))
            .bind(("ok", correct))
            .bind(("ms", ms))
            .await
            .expect("建作答失败")
            .check()
            .expect("建作答无错误");
    }

    #[derive(Debug, serde::Deserialize, surrealdb::types::SurrealValue)]
    struct SessionRow {
        status: String,
        answered_count: i64,
        correct_count: i64,
        elapsed_ms: i64,
        finished_at: Option<Datetime>,
    }

    async fn session_row(db: &Db, id: &RecordId) -> SessionRow {
        let rows: Vec<SessionRow> = db
            .client()
            .query(
                "SELECT status, answered_count, correct_count, elapsed_ms, finished_at \
                 FROM $s",
            )
            .bind(("s", id.clone()))
            .await
            .expect("读会话")
            .take(0)
            .expect("解析会话");
        rows.into_iter().next().expect("会话存在")
    }

    #[tokio::test]
    async fn stale_sessions_are_closed_with_recounted_totals() {
        let db = mem_db().await;
        let stale = seed_session(&db, "s_stale", "practice", "active", Some("me"), 60).await;
        seed_attempt(&db, &stale, "a1", true, 1200).await;
        seed_attempt(&db, &stale, "a2", false, 800).await;

        // 三种不该被碰的：可续刷的 paper、别的设备、刚创建还在跑
        let paper = seed_session(&db, "s_paper", "paper", "active", Some("me"), 60).await;
        let other = seed_session(&db, "s_other", "review", "active", Some("other"), 60).await;
        let fresh = seed_session(&db, "s_fresh", "random", "active", Some("me"), 0).await;

        let report = close_stale_sessions(&db, "me", 30).await.expect("收尾");
        assert_eq!(report.closed, 1, "{report:?}");
        assert_eq!(report.detail.len(), 1);
        assert!(report.detail[0].contains("practice"), "{report:?}");

        let closed = session_row(&db, &stale).await;
        assert_eq!(closed.status, "abandoned");
        assert_eq!(closed.answered_count, 2, "按 attempt 现算，不信任旧计数");
        assert_eq!(closed.correct_count, 1);
        assert_eq!(closed.elapsed_ms, 2000);
        assert!(closed.finished_at.is_some(), "必须写 finished_at");

        for (id, why) in [
            (&paper, "paper 靠 cursor 续刷，不能收"),
            (&other, "别的设备的会话不能动"),
            (&fresh, "闲置不够久，可能正在另一个终端跑"),
        ] {
            let row = session_row(&db, id).await;
            assert_eq!(row.status, "active", "{why}");
        }
    }

// ---------------- 抽题过滤（三种 filter 的 SQL 都要在 4.0.1 上真跑） ----------------

    async fn seed_q(db: &Db, key: &str, module: &str, weight: i64) -> RecordId {
        db.client()
            .query(
                "CREATE type::record('question', $key) CONTENT { \
                    module: $m, qtype: 'single', stem: '<p>题干</p>', \
                    options: [{ key: 'A', text: '甲' }], answer: ['A'], sources: [], \
                    weight: $w, tags: [], images: [], hash: $key, dup_candidates: [] }",
            )
            .bind(("key", key.to_string()))
            .bind(("m", module.to_string()))
            .bind(("w", weight))
            .await
            .expect("建题失败")
            .check()
            .expect("建题无错误");
        RecordId::new("question", key.to_string())
    }

    async fn mark_attempted(db: &Db, question: &RecordId, key: &str) {
        db.client()
            .query(
                "CREATE type::record('attempt', $key) CONTENT { \
                    question: $q, session: NONE, mode: 'practice', seq: 0, chosen: ['A'], \
                    correct: false, elapsed_ms: 1, answered_at: time::now(), \
                    device_id: 'me', created_at: time::now(), updated_at: time::now() }",
            )
            .bind(("key", key.to_string()))
            .bind(("q", question.clone()))
            .await
            .expect("写作答失败")
            .check()
            .expect("写作答无错误");
    }

    async fn mark_wrong_item(db: &Db, question: &RecordId) {
        db.client()
            .query(
                "CREATE review_item CONTENT { \
                    question: $q, state: 'learning', ease: 2.3, interval_days: 0.007, \
                    repetitions: 0, lapses: 1, due_at: time::now(), \
                    last_reviewed_at: time::now(), last_result: 'again', wrong_count: 2, \
                    device_id: 'me', created_at: time::now(), updated_at: time::now() }",
            )
            .bind(("q", question.clone()))
            .await
            .expect("建复习项失败")
            .check()
            .expect("建复习项无错误");
    }

    fn keys(rows: &[Question]) -> Vec<String> {
        let mut v: Vec<String> = rows
            .iter()
            .map(|q| rid_key(q.id.as_ref().expect("有 id")))
            .collect();
        v.sort();
        v
    }

    #[tokio::test]
    async fn pick_questions_honours_each_filter() {
        let db = mem_db().await;
        let fresh = seed_q(&db, "f1", "常识判断", 1).await;
        let done = seed_q(&db, "d1", "常识判断", 5).await;
        seed_q(&db, "other", "数量关系", 9).await;
        mark_attempted(&db, &done, "att1").await;
        mark_wrong_item(&db, &done).await;

        // All：先新后旧（两道都该在，且不越模块）
        let all = db
            .pick_questions(Some("常识判断"), 10, QuestionFilter::All, || 0.5)
            .await
            .expect("All");
        assert_eq!(keys(&all), vec!["question:d1", "question:f1"]);

        // New：只留没做过的
        let new = db
            .pick_questions(Some("常识判断"), 10, QuestionFilter::New, || 0.5)
            .await
            .expect("New");
        assert_eq!(keys(&new), vec!["question:f1"]);

        // Wrong：只留错题本里的
        let wrong = db
            .pick_questions(Some("常识判断"), 10, QuestionFilter::Wrong, || 0.5)
            .await
            .expect("Wrong");
        assert_eq!(keys(&wrong), vec!["question:d1"]);

        // 跨模块（module=None）时不做模块限制
        let wide = db
            .pick_questions(None, 10, QuestionFilter::All, || 0.5)
            .await
            .expect("跨模块");
        assert_eq!(wide.len(), 3);
        let _ = fresh;
    }

    #[tokio::test]
    async fn pick_questions_returns_empty_without_crash() {
        let db = mem_db().await;
        for filter in [
            QuestionFilter::All,
            QuestionFilter::New,
            QuestionFilter::Wrong,
        ] {
            let got = db
                .pick_questions(None, 5, filter, || 0.5)
                .await
                .expect("空库可查");
            assert!(got.is_empty(), "{filter:?} 空库应为空");
        }
    }

    #[tokio::test]
    async fn clean_database_reports_nothing() {
        let db = mem_db().await;
        let report = close_stale_sessions(&db, "me", 30).await.expect("收尾");
        assert!(report.is_empty(), "{report:?}");
    }
}
