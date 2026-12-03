//! 连接与 schema 形状：`Db`、认证通道、schema 行类型，以及时间 / RecordId 小工具。

use crate::config::AuthMode;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use surrealdb::engine::any::Any;
use surrealdb::opt::auth::{Database, Record, Root};
use surrealdb::types::{Datetime, RecordId, RecordIdKey, SurrealValue};
use surrealdb::Surreal;

pub struct Db {
    pub(crate) inner: Surreal<Any>,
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
}
