//! 「含图」标签回填：把 `images` 非空的历史题补上 `TAG_HAS_IMAGE`，反向也多退少补。
//!
//! # 为什么不放进迁移
//! `migrations/README.md` 第 6 条把「迁移不得改写 `question` 数据」定成硬规矩：题库是内容，
//! schema 迁移不该顺手改数据。所以这里做成独立命令，`retag` 先预览、`retag apply` 才写，
//! 导入器（`crates/importer`）在写入路径上已经会自动打标，这里只负责历史数据的补账。
//!
//! # 幂等与权限
//! 两条 `UPDATE` 都带条件（只碰"该加没加"和"该清没清"的题），重复执行 = 无操作。
//! 受限账号（`ROLES VIEWER`）对 `question` 没有写权限，SurrealDB 是**静默过滤**而不是报错，
//! 所以执行后必须复核计数：没归零就明确说"没有写权限"，不能报告成功。

use crate::db::Db;
use anyhow::Result;
use std::io::Write;
use surrealdb::engine::any::Any;
use surrealdb::types::SurrealValue;
use surrealdb::Surreal;

/// 回填计划（全部按题计）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetagPlan {
    /// `images` 非空的题数
    pub with_images: i64,
    /// 该加没加的题数
    pub to_add: i64,
    /// 该清没清的题数（历史脏数据 / 反向纠错）
    pub to_remove: i64,
    /// 题库总题数
    pub total: i64,
}

impl RetagPlan {
    /// 已经一致（无需写入）
    pub fn is_clean(&self) -> bool {
        self.to_add == 0 && self.to_remove == 0
    }
}

#[derive(Debug, SurrealValue)]
struct CountRow {
    n: i64,
}

const COUNT_WITH_IMAGES: &str = "SELECT count() AS n FROM question \
     WHERE array::len(images) > 0 GROUP ALL";
const COUNT_TO_ADD: &str = "SELECT count() AS n FROM question \
     WHERE array::len(images) > 0 AND !($tag INSIDE tags) GROUP ALL";
const COUNT_TO_REMOVE: &str = "SELECT count() AS n FROM question \
     WHERE array::len(images) = 0 AND ($tag INSIDE tags) GROUP ALL";
const COUNT_TOTAL: &str = "SELECT count() AS n FROM question GROUP ALL";

const UPDATE_ADD: &str = "UPDATE question SET tags = array::distinct(array::append(tags, $tag)) \
     WHERE array::len(images) > 0 AND !($tag INSIDE tags)";
const UPDATE_REMOVE: &str = "UPDATE question SET tags = array::filter(tags, |$t| $t != $tag) \
     WHERE array::len(images) = 0 AND ($tag INSIDE tags)";

/// 读当前计划（只读）
pub async fn plan(db: &Db) -> Result<RetagPlan> {
    plan_on(db.client()).await
}

async fn scalar(client: &Surreal<Any>, sql: &str, tag: &str) -> Result<i64> {
    let rows: Vec<CountRow> = client
        .query(sql)
        .bind(("tag", tag.to_string()))
        .await?
        .take(0)?;
    Ok(rows.first().map(|r| r.n).unwrap_or(0))
}

async fn plan_on(client: &Surreal<Any>) -> Result<RetagPlan> {
    let tag = shuati_core::model::TAG_HAS_IMAGE;
    Ok(RetagPlan {
        with_images: scalar(client, COUNT_WITH_IMAGES, tag).await?,
        to_add: scalar(client, COUNT_TO_ADD, tag).await?,
        to_remove: scalar(client, COUNT_TO_REMOVE, tag).await?,
        total: scalar(client, COUNT_TOTAL, tag).await?,
    })
}

/// 执行回填，返回**执行前**的计划；执行后请用 [`plan`] 复核。
pub async fn apply(db: &Db) -> Result<RetagPlan> {
    apply_on(db.client()).await
}

async fn apply_on(client: &Surreal<Any>) -> Result<RetagPlan> {
    let before = plan_on(client).await?;
    if before.is_clean() {
        return Ok(before);
    }
    let tag = shuati_core::model::TAG_HAS_IMAGE;
    if before.to_add > 0 {
        client
            .query(UPDATE_ADD)
            .bind(("tag", tag.to_string()))
            .await?
            .check()?;
    }
    if before.to_remove > 0 {
        client
            .query(UPDATE_REMOVE)
            .bind(("tag", tag.to_string()))
            .await?
            .check()?;
    }
    Ok(before)
}

/// `retag`（预览）/ `retag apply`（执行）
pub async fn flow(db: &Db, args: &[String], out: &mut impl Write) -> Result<()> {
    flow_on(db.client(), args, out).await
}

async fn flow_on(client: &Surreal<Any>, args: &[String], out: &mut impl Write) -> Result<()> {
    let apply_now = matches!(args.first().map(String::as_str), Some("apply"));
    if !args.is_empty() && !apply_now {
        writeln!(out, "用法：retag（预览）/ retag apply（执行回填）")?;
        return Ok(());
    }
    if !apply_now {
        let p = plan_on(client).await?;
        writeln!(
            out,
            "含图标签回填（预览）：题库 {} 题，其中 images 非空 {} 题",
            p.total, p.with_images
        )?;
        writeln!(out, "  待加标 {} 题 · 待清标 {} 题", p.to_add, p.to_remove)?;
        if p.is_clean() {
            writeln!(out, "已经是一致的，无需执行。")?;
        } else {
            writeln!(out, "输入 retag apply 执行（幂等，可重复跑；需要写权限）")?;
        }
        return Ok(());
    }

    let before = apply_on(client).await?;
    let after = plan_on(client).await?;
    if before.is_clean() {
        writeln!(out, "已经是一致的，本次没有改动。")?;
        return Ok(());
    }
    writeln!(
        out,
        "已加标 {} 题、清标 {} 题（images 非空 {} 题）",
        before.to_add, before.to_remove, before.with_images
    )?;
    if after.is_clean() {
        writeln!(out, "复核通过：待加标 0 / 待清标 0。")?;
    } else {
        writeln!(
            out,
            "警告：复核未通过（待加标 {} / 待清标 {}）——多半是没有 question 的写权限。\
             受限账号会被静默过滤，本命令必须用 root 连接执行。",
            after.to_add, after.to_remove
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use surrealdb::Surreal;

    const MIGRATION_V2: &str = include_str!("../../../migrations/shuati/0002_m2_m3_m4.surql");

    async fn mem_client() -> Surreal<Any> {
        let client = surrealdb::engine::any::connect("mem://")
            .await
            .expect("内存库可用");
        client
            .use_ns("shuati")
            .use_db("retag_test")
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
        client
    }

    async fn seed(client: &Surreal<Any>, key: &str, images: &[&str], tags: &[&str]) {
        client
            .query(
                "CREATE type::record('question', $key) CONTENT { \
                    module: '常识判断', qtype: 'single', stem: '<p>题干</p>', \
                    options: [{ key: 'A', text: '甲' }], answer: ['A'], sources: [], weight: 1, \
                    tags: $tags, images: $images, hash: $key, dup_candidates: [] }",
            )
            .bind(("key", key.to_string()))
            .bind(("tags", tags.iter().map(|s| s.to_string()).collect::<Vec<_>>()))
            .bind(("images", images.iter().map(|s| s.to_string()).collect::<Vec<_>>()))
            .await
            .expect("建题失败")
            .check()
            .expect("建题无错误");
    }

    async fn tags_of(client: &Surreal<Any>, key: &str) -> Vec<String> {
        #[derive(SurrealValue)]
        struct Row {
            tags: Vec<String>,
        }
        let rows: Vec<Row> = client
            .query("SELECT tags FROM type::record('question', $key)")
            .bind(("key", key.to_string()))
            .await
            .expect("读 tags")
            .take(0)
            .expect("解析 tags");
        rows.into_iter().next().expect("题目存在").tags
    }

    #[tokio::test]
    async fn plan_counts_and_apply_backfills_both_directions() {
        let client = mem_client().await;
        seed(&client, "a", &["images/x.png"], &["数学运算"]).await; // 该加
        seed(&client, "b", &[], &[shuati_core::model::TAG_HAS_IMAGE]).await; // 该清
        seed(&client, "c", &[], &["易错"]).await; // 不碰
        seed(&client, "d", &["images/y.png"], &[shuati_core::model::TAG_HAS_IMAGE]).await; // 已正确

        let before = plan_on(&client).await.expect("计划");
        assert_eq!(
            before,
            RetagPlan {
                with_images: 2,
                to_add: 1,
                to_remove: 1,
                total: 4
            }
        );

        apply_on(&client).await.expect("执行");
        let after = plan_on(&client).await.expect("复核计划");
        assert!(after.is_clean(), "{after:?}");

        assert_eq!(tags_of(&client, "a").await, vec!["数学运算", "含图"]);
        assert_eq!(tags_of(&client, "b").await, Vec::<String>::new());
        assert_eq!(tags_of(&client, "c").await, vec!["易错"]);
        assert_eq!(tags_of(&client, "d").await, vec!["含图"]);
    }

    #[tokio::test]
    async fn apply_is_idempotent() {
        let client = mem_client().await;
        seed(&client, "a", &["images/x.png"], &["数学运算"]).await;

        let first = apply_on(&client).await.expect("第一次");
        assert_eq!(first.to_add, 1);
        let second = apply_on(&client).await.expect("第二次");
        assert!(second.is_clean(), "第二次应无操作：{second:?}");
        assert_eq!(tags_of(&client, "a").await, vec!["数学运算", "含图"]);
    }

    #[tokio::test]
    async fn flow_apply_then_reports_clean() {
        let client = mem_client().await;
        seed(&client, "a", &["images/x.png"], &[]).await;

        let mut out = Vec::new();
        flow_on(&client, &[], &mut out).await.expect("预览");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("待加标 1 题"), "{text}");
        assert!(text.contains("输入 retag apply 执行"), "{text}");
        assert_eq!(plan_on(&client).await.expect("计划").to_add, 1, "预览不能写库");

        let mut out = Vec::new();
        flow_on(&client, &["apply".to_string()], &mut out)
            .await
            .expect("执行");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("已加标 1 题"), "{text}");
        assert!(text.contains("复核通过"), "{text}");
        assert_eq!(tags_of(&client, "a").await, vec!["含图"]);
    }

    #[tokio::test]
    async fn flow_rejects_unknown_subcommand() {
        let client = mem_client().await;
        let mut out = Vec::new();
        flow_on(&client, &["bogus".to_string()], &mut out)
            .await
            .expect("未知子命令");
        assert!(String::from_utf8(out).unwrap().contains("用法：retag"));
    }
}
