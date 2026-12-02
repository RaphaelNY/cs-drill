//! 迁移 runner：按版本号顺序把 `migrations/shuati/*.surql` 补到库里。
//!
//! # 版本语义
//!
//! 一个迁移文件 = 一个版本，文件名前缀（`0001` / `0002`）就是版本号，代码里
//! [`Migration::version`] 必须与之一致。库的当前版本记在 `meta:schema_version.version`，
//! 缺失或空表按 `0` 处理。只有 `version > 当前版本` 的迁移会被应用，因此
//! **版本只增不减**：重复执行、并发启动、手工改错版本号都不会让库倒退。
//!
//! 版本号不由迁移文件自己写。基线 `0001` 干脆不碰 `meta:schema_version`；`0002` 里那句
//! `UPSERT ... math::max` 是历史上手工应用时留下的。runner 在每个文件之后统一写
//! `version = math::max([version ?? 0, $ver])`，两条路收敛到同一个单调结果。
//! （4.0.1 里没有 `??=` 赋值算子，只有 `??` 取值空合并。）
//!
//! # 为什么 `include_str!` 内嵌而不是运行时读文件
//!
//! 1. **运行时不依赖目录布局**：`shuati` 是随包分发的 CLI，`migrations/` 不保证还在
//!    cwd 附近；内嵌后 `cargo run`、`cargo install`、Tauri 壳里行为一致。
//! 2. **schema 与代码同版本**：迁移文件改了没重新编译，不会出现"代码以为库里是新
//!    schema"的错配；旧二进制也不会读到新写的迁移文件。
//! 3. **单一真源**：`shuati-core` 的 v1 基线也用 `include_str!` 引同一个
//!    `0001_baseline.surql`，两边不会再各存一份 DDL 悄悄漂移。
//!
//! # 事务与幂等
//!
//! 每个迁移文件在**自己的事务**里执行：先跑文件里的 DDL，再推进版本号，最后提交。
//! 任一条语句报错就回滚，版本号不前进，下次重跑从同一个版本继续。两条保证互相独立：
//! 即使某个引擎对 DDL 的回滚不够彻底，版本号没推进也保证重跑一定从出错的那个文件
//! 开始；而所有 DDL 都是 `IF NOT EXISTS`，重跑本身幂等。
//!
//! 输出契约（`migrate`）：
//!
//! ```text
//! 当前版本 0 · 待应用 2 个迁移
//! 应用 0001_baseline（version 1）… 完成
//! 应用 0002_m2_m3_m4（version 2）… 完成
//! 当前版本 2 · 已应用 2 个迁移
//! ```
//!
//! 已是最新时只有一行 `已是最新（schema version 2）`，且不写库。
//!
//! # 新增一个迁移
//!
//! 1. 写文件：`migrations/shuati/0003_<name>.surql`，只增不改，全部 `DEFINE ... IF NOT EXISTS`；
//! 2. 加一行：`const THREE: &str = include_str!("../../../migrations/shuati/0003_<name>.surql");`
//!    并在 `MIGRATIONS` 表里追加 `Migration { version: 3, name: "0003_<name>", sql: THREE }`
//!    （保持 version 升序）；
//! 3. 跑 `migrate`：先 `migrate status` 看清单，再在 scratch 库 `migrate` 验证，最后上主库。

use std::io::Write;

use anyhow::{Context, Result};
use surrealdb::engine::any::Any;
use surrealdb::method::Transaction;
use surrealdb::types::SurrealValue;
use surrealdb::Surreal;

use crate::db::Db;

/// 一个版本化迁移：版本号决定顺序，`sql` 是编译期内嵌的脚本原文。
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
}

const BASELINE: &str = include_str!("../../../migrations/shuati/0001_baseline.surql");
const M2_M3_M4: &str = include_str!("../../../migrations/shuati/0002_m2_m3_m4.surql");
/// 0003 的原文由 `perms` 模块内嵌（那里还要拿它做权限语义的集成测试），
/// 这里直接复用同一个常量，避免同一份 SQL 被嵌进二进制两次。
const PERMISSIONS: &str = crate::perms::MIGRATION_SQL;
/// 0004：多用户（record access + owner 隔离）
const AUTH: &str = include_str!("../../../migrations/shuati/0004_auth.surql");

/// 全部已知迁移，**按 version 升序**；顺序即执行顺序。
static MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "0001_baseline",
        sql: BASELINE,
    },
    Migration {
        version: 2,
        name: "0002_m2_m3_m4",
        sql: M2_M3_M4,
    },
    Migration {
        version: 3,
        name: "0003_permissions",
        sql: PERMISSIONS,
    },
    Migration {
        version: 4,
        name: "0004_auth",
        sql: AUTH,
    },
];

/// 版本推进语句：单调取大，重复执行不降级（不用 4.0.1 不存在的 `??=`）。
const BUMP_VERSION: &str = "UPSERT meta:schema_version SET \
     app = 'shuati', \
     version = math::max([version ?? 0, $ver]), \
     updated_at = time::now()";

/// 全部迁移定义（版本升序），供调用方展示/断言。
pub fn migrations() -> &'static [Migration] {
    MIGRATIONS
}

/// 库的当前 schema 版本；`meta:schema_version` 缺失或没有 `version` 字段时按 0。
pub async fn current_version(db: &Db) -> Result<i64> {
    current_version_on(db.client()).await
}

/// 尚未应用的迁移（`version > 当前版本`，升序）。
pub async fn pending(db: &Db) -> Result<Vec<&'static Migration>> {
    pending_on(db.client()).await
}

/// 按序应用全部待应用迁移，返回本次应用的个数；已是最新时只打印提示、不写库。
pub async fn apply_pending(db: &Db, out: &mut impl Write) -> Result<usize> {
    apply_pending_on(db.client(), out).await
}

/// `migrate`（应用）/ `migrate status`（只读清单）两个子命令。
pub async fn flow(db: &Db, args: &[String], out: &mut impl Write) -> Result<()> {
    flow_on(db.client(), args, out).await
}

// ---------------------------------------------------------------------------
// 以下为可离线单测的内部实现：统一接 `Surreal<Any>`，公开函数只负责从 `Db` 取客户端
// （与 review.rs / paper.rs 同一套写法，`mem://` 内存库就能跑完整流程）。
// ---------------------------------------------------------------------------

/// `meta:schema_version.version` 的读模型；字段缺失时是 `None`。
#[derive(Debug, SurrealValue)]
struct VersionRow {
    version: Option<i64>,
}

/// 4.0.1 对不存在的表做**任何** SELECT 都会报 `The table 'x' does not exist`，
/// 所以读版本号前先问一次 `INFO FOR DB`。新建库没有 `meta` 表就是版本 0。
async fn table_exists(client: &Surreal<Any>, table: &str) -> Result<bool> {
    let info: Option<serde_json::Value> = client
        .query("INFO FOR DB")
        .await
        .context("读取库结构失败")?
        .take(0)
        .context("解析库结构失败")?;
    Ok(info
        .and_then(|v| {
            v.get("tables")
                .and_then(|tables| tables.as_object())
                .map(|tables| tables.contains_key(table))
        })
        .unwrap_or(false))
}

async fn current_version_on(client: &Surreal<Any>) -> Result<i64> {
    if !table_exists(client, "meta").await? {
        return Ok(0);
    }
    let mut res = client
        .query("SELECT version FROM meta:schema_version")
        .await
        .context("读取 meta:schema_version 失败")?;
    let rows: Vec<VersionRow> = res.take(0).context("解析 meta:schema_version 失败")?;
    Ok(rows.into_iter().next().and_then(|r| r.version).unwrap_or(0))
}

async fn pending_on(client: &Surreal<Any>) -> Result<Vec<&'static Migration>> {
    let current = current_version_on(client).await?;
    Ok(MIGRATIONS.iter().filter(|m| m.version > current).collect())
}

async fn apply_pending_on(client: &Surreal<Any>, out: &mut impl Write) -> Result<usize> {
    let current = current_version_on(client).await?;
    let todo: Vec<&Migration> = MIGRATIONS.iter().filter(|m| m.version > current).collect();

    if todo.is_empty() {
        writeln!(
            out,
            "{}",
            crate::ui::paint(
                crate::ui::Tone::Ok,
                &format!("已是最新（schema version {current}）")
            )
        )?;
        return Ok(0);
    }

    writeln!(out, "当前版本 {current} · 待应用 {} 个迁移", todo.len())?;
    let mut applied = 0usize;
    for m in todo {
        write!(out, "应用 {}（version {}）…", m.name, m.version)?;
        out.flush()?;
        match apply_one(client, m).await {
            Ok(()) => {
                writeln!(out, " {}", crate::ui::paint(crate::ui::Tone::Ok, "完成"))?;
                applied += 1;
            }
            Err(e) => {
                // 版本没推进：重跑从本文件开始，此前的版本已各自提交、不受影响。
                writeln!(out, " {}", crate::ui::paint(crate::ui::Tone::Bad, "失败"))?;
                return Err(e.context(format!(
                    "{} 应用失败，schema version 仍为 {current}（已回滚）",
                    m.name
                )));
            }
        }
    }

    let after = current_version_on(client).await?;
    writeln!(out, "当前版本 {after} · 已应用 {applied} 个迁移")?;
    Ok(applied)
}

/// 一个迁移 = 一个事务：DDL 与版本推进一起提交，出错一起回滚。
///
/// `begin` 会消费掉客户端句柄（事务绑死在一个 session 上），所以这里 clone 一份；
/// clone 出来的是同库同 ns 的独立 session，调用方的句柄继续可用。
async fn apply_one(client: &Surreal<Any>, m: &Migration) -> Result<()> {
    let tx = client
        .clone()
        .begin()
        .await
        .with_context(|| format!("开启事务失败（{}）", m.name))?;

    match apply_in_tx(&tx, m).await {
        Ok(()) => {
            tx.commit()
                .await
                .with_context(|| format!("提交 {} 失败（已回滚）", m.name))?;
            Ok(())
        }
        Err(e) => {
            // 显式回滚；即便此处失败，Transaction 丢弃时也会补一次 rollback。
            let _ = tx.cancel().await;
            Err(e)
        }
    }
}

async fn apply_in_tx(tx: &Transaction<Any>, m: &Migration) -> Result<()> {
    tx.query(m.sql)
        .await
        .with_context(|| format!("执行 {} 失败", m.name))?
        .check()
        .with_context(|| format!("{} 内有语句报错", m.name))?;

    // 版本推进必须和 DDL 同一个事务：DDL 成功而版本没写，重跑只是重复幂等 DDL；
    // 版本写了而 DDL 没成功才是真危险——所以两者同进同退。
    tx.query(BUMP_VERSION)
        .bind(("ver", m.version))
        .await
        .with_context(|| format!("推进 {} 的版本号失败", m.name))?
        .check()
        .with_context(|| format!("推进 {} 的版本号失败", m.name))?;
    Ok(())
}

async fn flow_on(client: &Surreal<Any>, args: &[String], out: &mut impl Write) -> Result<()> {
    match args.first().map(String::as_str) {
        None => {
            apply_pending_on(client, out).await?;
        }
        Some("status") => status_on(client, out).await?,
        Some(other) => writeln!(out, "用法：migrate [status]（未知子命令 {other:?}）")?,
    }
    Ok(())
}

/// 只读清单：全部迁移 + 已应用/待应用标记，不写库。
async fn status_on(client: &Surreal<Any>, out: &mut impl Write) -> Result<()> {
    let current = current_version_on(client).await?;
    writeln!(out)?;
    crate::ui::rule(
        out,
        "schema 迁移",
        &format!("version {current} · 共 {} 个", MIGRATIONS.len()),
    )?;
    for m in MIGRATIONS {
        let (mark, tone) = if m.version <= current {
            ("已应用", crate::ui::Tone::Ok)
        } else {
            ("待应用", crate::ui::Tone::Warn)
        };
        writeln!(
            out,
            "  {} {} {}",
            crate::ui::paint(tone, &format!("[{mark}]")),
            m.name,
            crate::ui::paint(crate::ui::Tone::Dim, &format!("version {}", m.version))
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 全新内存库：每个 `mem://` 连接是独立库，测试之间互不干扰。
    async fn test_client() -> Surreal<Any> {
        let client = surrealdb::engine::any::connect("mem://")
            .await
            .expect("内存引擎可用");
        client
            .use_ns("shuati")
            .use_db("migrate_test")
            .await
            .expect("命名空间可用");
        client
    }

    /// `INFO FOR DB` 的表数量：用来证明"没写库"（表不会凭空多出来）。
    async fn table_count(client: &Surreal<Any>) -> usize {
        let info: Option<serde_json::Value> = client
            .query("INFO FOR DB")
            .await
            .expect("INFO FOR DB 可用")
            .take(0)
            .expect("INFO FOR DB 可解析");
        info.and_then(|v| {
            v.get("tables")
                .and_then(|tables| tables.as_object())
                .map(|tables| tables.len())
        })
        .unwrap_or(0)
    }

    async fn has_field(client: &Surreal<Any>, table: &str, field: &str) -> bool {
        let info: Option<serde_json::Value> = client
            .query(format!("INFO FOR TABLE {table}"))
            .await
            .expect("INFO FOR TABLE 可用")
            .take(0)
            .expect("INFO FOR TABLE 可解析");
        info.and_then(|v| v.get("fields").and_then(|f| f.get(field)).cloned())
            .is_some()
    }

    async fn set_version(client: &Surreal<Any>, version: i64) {
        client
            .query(
                "UPSERT meta:schema_version SET app = 'shuati', version = $v, updated_at = time::now()",
            )
            .bind(("v", version))
            .await
            .expect("写版本号失败")
            .check()
            .expect("写版本号语句无错误");
    }

    fn text(out: &[u8]) -> String {
        String::from_utf8(out.to_vec()).expect("输出是 UTF-8")
    }

    #[tokio::test]
    async fn empty_db_sits_at_version_zero_with_every_migration_pending() {
        let client = test_client().await;
        assert_eq!(current_version_on(&client).await.unwrap(), 0);

        let todo = pending_on(&client).await.unwrap();
        let versions: Vec<i64> = todo.iter().map(|m| m.version).collect();
        let names: Vec<&str> = todo.iter().map(|m| m.name).collect();
        let expected_versions: Vec<i64> = migrations().iter().map(|m| m.version).collect();
        let expected_names: Vec<&str> = migrations().iter().map(|m| m.name).collect();
        assert_eq!(versions, expected_versions);
        assert_eq!(names, expected_names);
        assert_eq!(expected_names.first(), Some(&"0001_baseline"));
        assert_eq!(expected_names.last(), Some(&"0004_auth"));
    }

    #[tokio::test]
    async fn applies_both_migrations_up_to_version_two() {
        let client = test_client().await;
        let mut out = Vec::new();

        let applied = apply_pending_on(&client, &mut out).await.unwrap();
        let printed = text(&out);

        let total = migrations().len();
        assert_eq!(applied, total);
        assert_eq!(
            current_version_on(&client).await.unwrap(),
            migrations().last().unwrap().version
        );
        // 两个文件都真的跑了：v1 的 meta/question + v2 的 7 张表
        assert_eq!(table_count(&client).await, 10, "0004 新增 user 表，其余只加字段/权限");
        assert!(has_field(&client, "question", "hash").await);
        assert!(has_field(&client, "attempt", "answered_at").await);
        assert!(printed.contains(&format!("当前版本 0 · 待应用 {total} 个迁移")));
        assert!(printed.contains("应用 0001_baseline（version 1）… 完成"));
        assert!(printed.contains("应用 0002_m2_m3_m4（version 2）… 完成"));
        assert!(printed.contains(&format!("当前版本 {} · 已应用 {total} 个迁移", migrations().last().unwrap().version)));
        assert!(pending_on(&client).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn second_run_applies_nothing_and_keeps_version() {
        let client = test_client().await;
        apply_pending_on(&client, &mut Vec::new()).await.unwrap();
        let tables_before = table_count(&client).await;

        let mut out = Vec::new();
        let applied = apply_pending_on(&client, &mut out).await.unwrap();
        let printed = text(&out);

        assert_eq!(applied, 0);
        let latest = migrations().last().unwrap().version;
        assert_eq!(current_version_on(&client).await.unwrap(), latest);
        assert_eq!(table_count(&client).await, tables_before);
        assert!(printed.contains(&format!("已是最新（schema version {latest}）")));
        assert!(pending_on(&client).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn status_is_read_only() {
        let client = test_client().await;
        apply_pending_on(&client, &mut Vec::new()).await.unwrap();
        let version_before = current_version_on(&client).await.unwrap();
        let tables_before = table_count(&client).await;

        let mut out = Vec::new();
        flow_on(&client, &["status".to_string()], &mut out)
            .await
            .unwrap();
        let printed = text(&out);

        assert_eq!(current_version_on(&client).await.unwrap(), version_before);
        assert_eq!(table_count(&client).await, tables_before);
        let latest = migrations().last().unwrap().version;
        assert!(printed.contains(&format!(
            "version {latest} · 共 {} 个",
            migrations().len()
        )));
        assert!(printed.contains("[已应用] 0001_baseline version 1"));
        assert!(printed.contains(&format!(
            "[已应用] 0004_auth version {latest}"
        )));
    }

    #[tokio::test]
    async fn status_marks_pending_on_empty_db_without_writing() {
        let client = test_client().await;
        let mut out = Vec::new();
        flow_on(&client, &["status".to_string()], &mut out)
            .await
            .unwrap();

        assert_eq!(current_version_on(&client).await.unwrap(), 0);
        assert_eq!(table_count(&client).await, 0, "status 不该建表");
        let printed = text(&out);
        assert!(printed.contains("[待应用] 0001_baseline version 1"));
        assert!(printed.contains("[待应用] 0002_m2_m3_m4 version 2"));
    }

    #[tokio::test]
    async fn half_applied_db_only_gets_the_missing_migration() {
        let client = test_client().await;
        // 模拟"只有 0001 已在库上"：跑 0001，再把版本号手工置 1
        apply_one(&client, &MIGRATIONS[0]).await.unwrap();
        set_version(&client, 1).await;

        assert_eq!(current_version_on(&client).await.unwrap(), 1);
        let todo = pending_on(&client).await.unwrap();
        let expected: Vec<&str> = migrations()
            .iter()
            .filter(|m| m.version > 1)
            .map(|m| m.name)
            .collect();
        assert_eq!(todo.iter().map(|m| m.name).collect::<Vec<_>>(), expected);

        let mut out = Vec::new();
        let applied = apply_pending_on(&client, &mut out).await.unwrap();
        assert_eq!(applied, expected.len());
        assert_eq!(
            current_version_on(&client).await.unwrap(),
            migrations().last().unwrap().version
        );
        // 0002 的表补上了，0001 的题表仍在
        assert!(has_field(&client, "review_item", "due_at").await);
        assert!(has_field(&client, "question", "hash").await);
        assert!(!text(&out).contains("应用 0001_baseline"));
    }

    /// 回滚语义：事务里做完 DDL 后取消，DDL 不留痕。
    #[tokio::test]
    async fn cancelled_transaction_rolls_ddl_back() {
        let client = test_client().await;
        apply_pending_on(&client, &mut Vec::new()).await.unwrap();
        assert!(!has_field(&client, "question", "migrate_probe").await);

        let tx = client.clone().begin().await.unwrap();
        tx.query("DEFINE FIELD IF NOT EXISTS migrate_probe ON question TYPE int")
            .await
            .unwrap()
            .check()
            .unwrap();
        tx.cancel().await.unwrap();

        assert!(
            !has_field(&client, "question", "migrate_probe").await,
            "取消的事务不该留下 DDL"
        );
        assert_eq!(
            current_version_on(&client).await.unwrap(),
            migrations().last().unwrap().version
        );
    }

    /// 坏迁移：DDL 成功、随后语句报错 → 整个事务回滚，版本不推进，库可重跑。
    ///
    /// `THROW` 是运行期错误（4.0.1 里 `THIS IS NOT SURREALQL` 反倒能被当成表达式放过），
    /// 正好用来验证"同一个事务里的 DDL 也跟着回滚"。
    #[tokio::test]
    async fn broken_migration_fails_without_advancing_version() {
        static BROKEN: Migration = Migration {
            version: 3,
            name: "0003_broken",
            sql: "DEFINE FIELD IF NOT EXISTS migrate_broken ON question TYPE int;\nTHROW 'boom';",
        };

        let client = test_client().await;
        apply_pending_on(&client, &mut Vec::new()).await.unwrap();
        assert!(!has_field(&client, "question", "migrate_broken").await);

        let err = apply_one(&client, &BROKEN).await;
        assert!(err.is_err(), "坏 SQL 应该报错");
        assert_eq!(
            current_version_on(&client).await.unwrap(),
            migrations().last().unwrap().version
        );
        assert!(
            !has_field(&client, "question", "migrate_broken").await,
            "失败迁移的 DDL 不该留在库里"
        );
        assert!(pending_on(&client).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn flow_plain_migrate_applies_and_unknown_arg_prints_usage() {
        let client = test_client().await;

        let mut out = Vec::new();
        flow_on(&client, &[], &mut out).await.unwrap();
        assert_eq!(
            current_version_on(&client).await.unwrap(),
            migrations().last().unwrap().version
        );
        assert!(text(&out).contains(&format!("已应用 {} 个迁移", migrations().len())));

        let mut out = Vec::new();
        flow_on(&client, &["bogus".to_string()], &mut out)
            .await
            .unwrap();
        assert!(text(&out).contains("用法：migrate [status]"));
        assert_eq!(
            current_version_on(&client).await.unwrap(),
            migrations().last().unwrap().version
        );
    }
}
