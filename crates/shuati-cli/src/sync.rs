//! M4 同步：设备登记、每资源游标、跨设备增量报告、用户数据完整性体检。
//!
//! ## 现实：单用户、多设备、共用一个线上库
//!
//! 所有设备连的是同一个 SurrealDB 库（`ns=shuati` / `db=main`），`sync_device` 一行一台
//! 设备，`sync_cursor` 一行「某设备 × 某资源」。因此本模块做的是**记账 + 报告 + 体检**，
//! 不是离线复制器：没有本地影子库，没有 push/pull 合并，也没有墓碑（tombstone）机制。
//!
//! ## 为什么不需要客户端之间的离线合并
//!
//! 四张用户数据表在设计上就把冲突消掉了（见 `migrations/shuati/0002_m2_m3_m4.surql`）：
//!
//! - `review_item` / `note`：id 由 question 的确定性 key 派生（`review_item:⟨question key⟩`、
//!   `note:⟨question key⟩`），两台设备各建一条会撞成同一条记录，不会出现重复行；唯一索引
//!   `idx_review_item_question` / `idx_note_question` 兜底。
//! - `attempt`：只追加（append-only），不改不删，天然无冲突。
//! - `practice_session`：按 `updated_at` 后写胜出（LWW），同毫秒用 `device_id` 字典序兜底；
//!   放弃会话用 `status='abandoned'` 表达，不做物理删除。
//!
//! 于是「同步」只剩两件事：告诉用户「自上次同步以来别的设备写了什么」，以及把本机游标推进到
//! 当前时刻。**本模块不搬运任何数据**：`sync` 的产出是给人看的报告与体检结论。
//!
//! ## 游标语义
//!
//! `sync_cursor.last_pulled_at` 是「本机已经报告过的写入截止时刻」：
//!
//! - [`deltas`] **只读**：按 `updated_at > last_pulled_at` 且 `device_id != 本机` 统计行数，
//!   不推进游标（`sync status` 靠这一点做纯查询）；
//! - [`commit_cursors`] 用提交时刻的 `time::now()` 推进游标，`sync` 在打印完增量后调用，
//!   四个资源共用同一个时刻，避免游标互相错开；
//! - 游标为空（首次同步，或某资源后来才纳入同步范围）时不做时间过滤，把现有存量记成基线。
//!
//! 已知取舍：从「统计增量」到「推进游标」之间是毫秒级窗口，落在这个窗口里的其他设备写入会被
//! 记到本机游标之后（本次不报、下次也不报）。单用户场景可以接受——这份报告是提示性的，不回写
//! 任何数据；要做到「一次写入都不漏」，得等离线优先那套 push/pull 账本。
//!
//! `last_pushed_at` 目前保持为空：本期没有推送/回填，字段留给将来的离线优先实现。
//!
//! ## 体检项（[`integrity`]）
//!
//! - `dup_reviews` / `dup_notes`：同一 question 出现多条的组数。唯一索引保证恒为 0，
//!   >0 说明索引被绕过（例如手工写入），调用方应报警；
//! - `active_sessions`：`status='active'` 的会话数（可续刷）；
//! - `stale_active`：其中 `updated_at` 超过 7 天（报告层 `STALE_DAYS`）没动静的（提示用户 `resume`）；
//! - `orphan_attempts`：`session IS NONE` 的 attempt 数（信息项，兼容「没有会话的单题练习」）。
//!
//! ## 推迟项
//!
//! 离线优先（本地嵌入库 + push/pull 合并 + 墓碑）不在本期范围：本模块不写本地库、不改主流程
//! 的 `attempt` / `practice_session` 写入路径，也不解决「离线期间两台设备各改同一条」之外的
//! 合并问题（那类问题已由确定性 id / append-only / LWW 消化）。

pub mod devices;
pub mod report;

use std::io::Write;

use anyhow::Result;

use crate::db::Db;

pub use devices::{devices, platform_label, register_device, DeviceRow};
pub use report::{
    commit_cursors, deltas, fmt_ago, integrity, summarize_delta, Integrity, ResourceDelta,
};

use report::{fmt_dt, print_deltas, print_integrity};

/// 同步范围内的四类用户数据。题库与套卷是内容数据，不参与同步。
pub struct Resource {
    /// 资源名，与 SurrealDB 表名一致
    pub name: &'static str,
}

impl Resource {
    pub const PRACTICE_SESSION: Resource = Resource {
        name: "practice_session",
    };
    pub const ATTEMPT: Resource = Resource { name: "attempt" };
    pub const REVIEW_ITEM: Resource = Resource {
        name: "review_item",
    };
    pub const NOTE: Resource = Resource { name: "note" };
}

/// 资源名清单（顺序即 `sync` / `sync status` 的输出顺序）
static RESOURCE_NAMES: [&str; 4] = [
    Resource::PRACTICE_SESSION.name,
    Resource::ATTEMPT.name,
    Resource::REVIEW_ITEM.name,
    Resource::NOTE.name,
];

/// 同步范围内的资源名（四个，顺序固定）
pub fn resources() -> &'static [&'static str] {
    &RESOURCE_NAMES
}

/// `sync_cursor` 的确定性记录 key：`{device_id}__{resource}`。
///
/// device_id 默认取 hostname，可能含 `:`、空格、中文；这些字符进了记录 key 只会被 SurrealDB
/// 加引号渲染，不影响正确性。资源名固定为 [`resources`] 里的四个且都不含 `__`，所以按最后一个
/// `__` 切开总能唯一还原 `(device_id, resource)`，不会撞车。
pub fn cursor_id(device_id: &str, resource: &str) -> String {
    format!("{device_id}__{resource}")
}

// ---------------------------------------------------------------- 交互流程

/// `sync [devices|status]`
pub async fn flow(db: &Db, device_id: &str, args: &[String], out: &mut impl Write) -> Result<()> {
    match args.first().map(String::as_str) {
        None => full_sync(db, device_id, out).await,
        Some("devices") => show_devices(db, device_id, out).await,
        Some("status") => show_status(db, device_id, out).await,
        Some(_) => {
            writeln!(out, "用法：sync [devices|status]")?;
            Ok(())
        }
    }
}

/// 默认 `sync`：登记 → 设备列表 → 增量报告 → 推进游标 → 体检
async fn full_sync(db: &Db, device_id: &str, out: &mut impl Write) -> Result<()> {
    register_device(db, device_id).await?;
    show_devices(db, device_id, out).await?;

    let delta_rows = deltas(db, device_id).await?;
    print_deltas(&delta_rows, out)?;
    commit_cursors(db, device_id, &delta_rows).await?;

    print_integrity(&integrity(db).await?, out)?;

    writeln!(
        out,
        "\n{}",
        crate::ui::paint(
            crate::ui::Tone::Ok,
            &format!("✓ 同步完成（本次推进 {} 个资源游标）", delta_rows.len())
        )
    )?;
    Ok(())
}

/// 设备列表：本机一行 + 台数 + 其他设备逐行
async fn show_devices(db: &Db, device_id: &str, out: &mut impl Write) -> Result<()> {
    let rows = devices(db).await?;
    let others: Vec<&DeviceRow> = rows.iter().filter(|r| r.id.as_str() != device_id).collect();
    crate::ui::section(out, "设备")?;
    writeln!(
        out,
        "  {} {} {}",
        crate::ui::paint(crate::ui::Tone::Dim, "本机"),
        crate::ui::paint(crate::ui::Tone::Title, device_id),
        crate::ui::paint(
            crate::ui::Tone::Dim,
            &format!("· {} · {}", platform_label(), env!("CARGO_PKG_VERSION"))
        )
    )?;
    writeln!(
        out,
        "库内共 {} 台设备（{} 台非本机）",
        rows.len(),
        others.len()
    )?;
    let now = chrono::Utc::now();
    for row in others {
        let ago = fmt_ago((now - row.last_seen_at.into_inner()).num_seconds());
        writeln!(
            out,
            "  - {} ({}) 最后活跃 {}",
            row.device_name, row.platform, ago
        )?;
    }
    Ok(())
}

/// `sync status`：只报游标与待拉条数，不推进游标
async fn show_status(db: &Db, device_id: &str, out: &mut impl Write) -> Result<()> {
    for delta in deltas(db, device_id).await? {
        match delta.since {
            Some(since) => writeln!(
                out,
                "游标：{} {}（待拉 {} 条）",
                delta.resource,
                fmt_dt(&since),
                delta.rows
            )?,
            None => writeln!(
                out,
                "游标：{}（无游标，待拉 {} 条）",
                delta.resource, delta.rows
            )?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resources_are_the_four_user_tables() {
        assert_eq!(
            resources(),
            &["practice_session", "attempt", "review_item", "note"]
        );
        assert_eq!(Resource::ATTEMPT.name, "attempt");
    }

    #[test]
    fn cursor_id_is_deterministic() {
        assert_eq!(cursor_id("mac", "attempt"), "mac__attempt");
        assert_eq!(cursor_id("mac", "attempt"), cursor_id("mac", "attempt"));
        assert_ne!(cursor_id("mac", "attempt"), cursor_id("mac", "note"));
        assert_ne!(cursor_id("mac", "attempt"), cursor_id("pc", "attempt"));
    }

    #[test]
    fn cursor_id_survives_awkward_device_ids() {
        // 资源名都不含 "__"，按最后一个 "__" 切开总能还原 (device_id, resource)
        for device in ["mac", "Mac Book:Pro", "a__b", "设备·一号", "host/1"] {
            for &resource in resources() {
                let key = cursor_id(device, resource);
                assert!(key.starts_with(device), "{key}");
                let (head, tail) = key.rsplit_once("__").expect("含分隔符");
                assert_eq!(head, device);
                assert_eq!(tail, resource);
            }
        }
        // 四资源 × 若干设备，key 两两不同
        let mut keys: Vec<String> = Vec::new();
        for device in ["mac", "a__b", "Mac Book:Pro"] {
            for &resource in resources() {
                keys.push(cursor_id(device, resource));
            }
        }
        let total = keys.len();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), total);
    }
}

/// DB 层集成测试：内存引擎 + v2 schema，不连线上库（也不碰 `Db`，直接驱动 `*_on` 实现）。
#[cfg(test)]
mod db_tests {
    use super::devices::{devices_on, host_label, register_on};
    use super::report::{commit_cursors_on, deltas_on, integrity_on, stale_before};
    use super::*;
    use surrealdb::engine::any::Any;
    use surrealdb::types::{Datetime, SurrealValue};
    use surrealdb::Surreal;

    const MIGRATION_V2: &str = include_str!("../../../migrations/shuati/0002_m2_m3_m4.surql");
    /// 多用户：sync_device / sync_cursor 的 owner 与写入语句对齐
    const MIGRATION_V4: &str = include_str!("../../../migrations/shuati/0004_auth.surql");

    /// 每个用例一个独立的内存库
    async fn client() -> Surreal<Any> {
        let client = surrealdb::engine::any::connect("mem://")
            .await
            .expect("内存引擎可用");
        client
            .use_ns("shuati")
            .use_db("m4_sync_test")
            .await
            .expect("命名空间可用");
        client
            .query(MIGRATION_V2)
            .await
            .expect("v2 schema 应用失败")
            .check()
            .expect("v2 schema 无错误");
        client
            .query(MIGRATION_V4)
            .await
            .expect("v4 schema 应用失败")
            .check()
            .expect("v4 schema 无错误");
        client
    }

    fn minutes_ago(minutes: i64) -> Datetime {
        (chrono::Utc::now() - chrono::Duration::try_minutes(minutes).expect("分钟合法")).into()
    }

    /// 造一条 attempt（`updated_at` 可控，`session` 可选）
    async fn seed_attempt(
        client: &Surreal<Any>,
        device: &str,
        updated_at: Datetime,
        session: Option<&str>,
    ) {
        client
            .query(
                "CREATE attempt CONTENT {
                    question: type::record('question', 'q1'), mode: 'practice',
                    chosen: ['A'], correct: false, elapsed_ms: 10,
                    answered_at: time::now(), session: $session_id, device_id: $device,
                    created_at: time::now(), updated_at: $updated_at
                }",
            )
            .bind(("device", device.to_string()))
            .bind(("updated_at", updated_at))
            .bind((
                "session_id",
                session.map(|s| surrealdb::types::RecordId::new("practice_session", s.to_string())),
            ))
            .await
            .expect("建 attempt 失败")
            .check()
            .expect("建 attempt 语句无错误");
    }

    #[tokio::test]
    async fn register_lists_device_and_keeps_created_at() {
        let client = client().await;
        // device_id 带空格和冒号：记录 key 会被引号包起来，取出来必须还是原样
        let me = "Mac Book:Pro";

        register_on(&client, me).await.expect("登记设备");
        let rows = devices_on(&client).await.expect("列设备");
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].id, me, "id 应该是纯 device_id：{rows:?}");
        assert_eq!(rows[0].platform, platform_label());
        assert_eq!(rows[0].device_name, host_label(me));

        #[derive(Debug, SurrealValue)]
        struct Stamp {
            created_at: Datetime,
        }
        let read_created = |client: Surreal<Any>| async move {
            // 记录 id 现在带 owner 前缀（多用户同机各记各的），按 device_id 字段查更稳
            let mut res = client
                .query("SELECT created_at FROM sync_device WHERE device_id = $me")
                .bind(("me", "Mac Book:Pro".to_string()))
                .await
                .expect("读 created_at");
            let rows: Vec<Stamp> = res.take(0).expect("解 created_at");
            rows[0].created_at
        };
        let created_before = read_created(client.clone()).await;
        let seen_before = rows[0].last_seen_at;

        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        register_on(&client, me).await.expect("再登记");
        let rows = devices_on(&client).await.expect("再列设备");
        assert_eq!(rows.len(), 1, "登记是幂等的：{rows:?}");
        assert!(rows[0].last_seen_at >= seen_before, "last_seen_at 前进");
        assert_eq!(
            created_before,
            read_created(client.clone()).await,
            "created_at 只在首次写入时落值"
        );
    }

    #[tokio::test]
    async fn deltas_ignore_self_and_cursors_advance_once() {
        let client = client().await;
        let me = "this-device";

        register_on(&client, me).await.expect("登记设备");
        let first = deltas_on(&client, me).await.expect("首同步增量");
        assert_eq!(first.len(), resources().len());
        assert!(
            first.iter().all(|d| d.since.is_none() && d.rows == 0),
            "{first:?}"
        );

        // 两台设备各写一条：只有别的设备算增量
        seed_attempt(&client, "other-device", minutes_ago(10), None).await;
        seed_attempt(&client, me, minutes_ago(10), None).await;
        let d = deltas_on(&client, me).await.expect("增量");
        let attempt = d
            .iter()
            .find(|x| x.resource == "attempt")
            .expect("有 attempt");
        assert_eq!(attempt.rows, 1, "只算别的设备：{d:?}");
        assert!(attempt.since.is_none(), "还不该有游标");

        // 推进游标：四条一起前移，重复推进不炸（确定性 key + 唯一索引）
        commit_cursors_on(&client, me, &d).await.expect("推进游标");
        commit_cursors_on(&client, me, &d)
            .await
            .expect("重复推进游标");
        let after = deltas_on(&client, me).await.expect("推进后增量");
        assert!(
            after.iter().all(|x| x.since.is_some() && x.rows == 0),
            "{after:?}"
        );
        assert!(
            after.iter().all(|x| x.since == after[0].since),
            "四个资源共用同一时刻：{after:?}"
        );

        // 游标之后的新写入重新出现（本机自己的仍然不算）
        seed_attempt(&client, "other-device", crate::db::now(), None).await;
        seed_attempt(&client, me, crate::db::now(), None).await;
        let later = deltas_on(&client, me).await.expect("再增量");
        let attempt = later
            .iter()
            .find(|x| x.resource == "attempt")
            .expect("有 attempt");
        assert_eq!(attempt.rows, 1, "游标后只出现别人的那条：{later:?}");
    }

    #[tokio::test]
    async fn integrity_counts_sessions_and_orphans() {
        let client = client().await;
        let me = "this-device";

        let empty = integrity_on(&client).await.expect("空库体检");
        assert_eq!(
            empty,
            Integrity {
                dup_reviews: 0,
                dup_notes: 0,
                active_sessions: 0,
                stale_active: 0,
                orphan_attempts: 0,
            }
        );

        // 一条 30 天没动静的 active 会话 + 一条有 session 的 attempt + 一条没有的
        client
            .query(
                "CREATE practice_session CONTENT {
                    mode: 'practice', status: 'active', order_mode: 'random', weighted: true,
                    question_count: 1, questions: [], cursor: 0, answered_count: 0,
                    correct_count: 0, started_at: time::now(), elapsed_ms: 0,
                    device_id: $device, created_at: time::now(), updated_at: $old
                }",
            )
            .bind(("device", me.to_string()))
            .bind(("old", stale_before(30)))
            .await
            .expect("建会话失败")
            .check()
            .expect("建会话语句无错误");
        seed_attempt(&client, me, crate::db::now(), None).await;
        seed_attempt(&client, me, crate::db::now(), Some("s1")).await;

        let report = integrity_on(&client).await.expect("体检");
        assert_eq!(report.active_sessions, 1, "{report:?}");
        assert_eq!(report.stale_active, 1, "30 天没动静算陈旧：{report:?}");
        assert_eq!(
            report.orphan_attempts, 1,
            "只算没有 session 的那条：{report:?}"
        );
        assert_eq!(report.dup_reviews, 0, "唯一索引下不该有重复：{report:?}");
        assert_eq!(report.dup_notes, 0, "唯一索引下不该有重复：{report:?}");
    }
}
