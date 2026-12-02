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
//! - `stale_active`：其中 `updated_at` 超过 [`STALE_DAYS`] 天没动静的（提示用户 `resume`）；
//! - `orphan_attempts`：`session IS NONE` 的 attempt 数（信息项，兼容「没有会话的单题练习」）。
//!
//! ## 推迟项
//!
//! 离线优先（本地嵌入库 + push/pull 合并 + 墓碑）不在本期范围：本模块不写本地库、不改主流程
//! 的 `attempt` / `practice_session` 写入路径，也不解决「离线期间两台设备各改同一条」之外的
//! 合并问题（那类问题已由确定性 id / append-only / LWW 消化）。

use crate::db::Db;
use anyhow::{Context, Result};
use chrono::SecondsFormat;
use std::io::Write;
use surrealdb::engine::any::Any;
use surrealdb::types::{Datetime, SurrealValue};
use surrealdb::Surreal;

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

/// 超过这么多天没动静的 active 会话算「陈旧」
const STALE_DAYS: i64 = 7;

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

/// 平台标签：通常就是 `std::env::consts::OS`（`macos` / `linux` / `windows` …）。
pub fn platform_label() -> String {
    match std::env::consts::OS {
        "" => "unknown".into(),
        other => other.into(),
    }
}

/// 秒差 → 人话。负数（时钟漂移）与不足 1 分钟统一说「刚刚」。
pub fn fmt_ago(secs: i64) -> String {
    if secs < 60 {
        return "刚刚".into();
    }
    let minutes = secs / 60;
    if minutes < 60 {
        return format!("{minutes} 分钟前");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours} 小时前");
    }
    format!("{} 天前", hours / 24)
}

/// 单资源增量的一行播报。
pub fn summarize_delta(name: &str, rows: i64) -> String {
    format!("{name}：其他设备新增 {rows} 条")
}

/// 游标时刻的展示格式：UTC、秒精度（`2026-11-30T10:00:00Z`）。
fn fmt_dt(at: &Datetime) -> String {
    (*at).into_inner().to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// 本机名：hostname（取不到或为空时退回 device_id）
fn host_label(device_id: &str) -> String {
    hostname::get()
        .map(|h| h.to_string_lossy().into_owned())
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| device_id.to_string())
}

// ---------------------------------------------------------------- 数据行

/// 设备登记行。`id` 是记录的 key（即 device_id 本身），便于和本机 device_id 直接比较。
#[derive(Debug, Clone, SurrealValue)]
pub struct DeviceRow {
    pub id: String,
    pub device_name: String,
    pub platform: String,
    pub last_seen_at: Datetime,
}

/// 单资源增量：`rows` 是其他设备自 `since` 以来的写入条数，`since` 为空表示还没游标。
#[derive(Debug, Clone)]
pub struct ResourceDelta {
    pub resource: &'static str,
    pub rows: i64,
    pub since: Option<Datetime>,
}

/// 数据完整性体检结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Integrity {
    pub dup_reviews: i64,
    pub dup_notes: i64,
    pub active_sessions: i64,
    pub stale_active: i64,
    pub orphan_attempts: i64,
}

/// `count() ... GROUP ALL` 的结果行
#[derive(Debug, Clone, SurrealValue)]
struct CountRow {
    n: i64,
}

/// 游标读取结果行：查询已经滤掉 `last_pulled_at` 为 NONE 的行，所以这里用非 Option，
/// 避免 NONE / NULL 在传输层的歧义（只有真正执行过的游标才会被解出来）。
#[derive(Debug, Clone, SurrealValue)]
struct CursorRow {
    last_pulled_at: Datetime,
}

// ---------------------------------------------------------------- SurrealQL

/// 设备登记：`sync_device:⟨device_id⟩` 一行，每次刷新 `last_seen_at`，
/// `created_at` 只在首次写入时落值。
///
/// 注：服务端 4.0.1 把 `type::thing` 改名成 `type::record`，也**没有** `??=` 赋值算子，
/// 所以「仅首次写入」用 `created_at = created_at ?? time::now()` 表达。
const UPSERT_DEVICE: &str = "\
UPSERT type::record('sync_device', string::concat(type::string($auth.id ?? 'root'), ':', $me)) SET
    device_id = $me,
    device_name = $name,
    platform = $platform,
    app_version = $version,
    owner = $auth.id,
    last_seen_at = time::now(),
    created_at = created_at ?? time::now(),
    updated_at = time::now()";

/// 设备列表。`id.id()` 取记录的 key（纯 device_id，不带表名与引号）。
const SELECT_DEVICES: &str = "\
SELECT (device_id ?? type::string(id.id())) AS id, device_name, platform, last_seen_at
FROM sync_device ORDER BY last_seen_at DESC";

/// 单资源游标（`IS NOT NONE` 让「没推进过游标」表现为「没有结果行」）
const SELECT_CURSOR: &str = "\
SELECT last_pulled_at FROM sync_cursor
WHERE device_id = $me AND resource = $res AND last_pulled_at IS NOT NONE";

/// 单资源增量：`$since` 为空（无游标）时不做时间过滤，把存量全算进基线；
/// `device_id != $me` 保证本机自己的写入不会被算成「其他设备的新写入」。
const COUNT_DELTA: &str = "\
SELECT count() AS n FROM type::table($res)
WHERE ($since IS NONE OR updated_at > $since) AND device_id != $me
GROUP ALL";

/// 体检：五条独立统计，按语句下标取结果。
const INTEGRITY_SQL: &str = "\
SELECT count() AS n FROM (SELECT question, count() AS c FROM review_item GROUP BY question) WHERE c > 1 GROUP ALL;
SELECT count() AS n FROM (SELECT question, count() AS c FROM note GROUP BY question) WHERE c > 1 GROUP ALL;
SELECT count() AS n FROM practice_session WHERE status = 'active' GROUP ALL;
SELECT count() AS n FROM practice_session WHERE status = 'active' AND updated_at < $stale GROUP ALL;
SELECT count() AS n FROM attempt WHERE session IS NONE GROUP ALL";

/// 单条游标推进语句（`i` 只用来区分参数名）
fn cursor_upsert_sql(i: usize) -> String {
    format!(
        "UPSERT type::record('sync_cursor', string::concat(type::string($auth.id ?? 'root'), ':', $key{i})) SET \
         device_id = $me, resource = $res{i}, owner = $auth.id, \
         last_pulled_at = $at, updated_at = time::now();"
    )
}

// ---------------------------------------------------------------- DB 层
//
// 实现都拿裸连接（`&Surreal<Any>`），对外的 `&Db` 版本只是薄包装：一是让本文件能用内存引擎
// 把真实 SQL 与解码跑一遍（见 `db_tests`），二是把「SQL 细节」和「连接对象」解耦。

/// 登记（或刷新）本机设备。每次 `sync` 都会调用，幂等。
pub async fn register_device(db: &Db, device_id: &str) -> Result<()> {
    register_on(db.client(), device_id).await
}

/// 全部已登记设备，按 `last_seen_at` 倒序（本机刚登记过，通常在最前）。
pub async fn devices(db: &Db) -> Result<Vec<DeviceRow>> {
    devices_on(db.client()).await
}

/// 四个资源的增量统计，**不推进游标**（纯查询）。
pub async fn deltas(db: &Db, device_id: &str) -> Result<Vec<ResourceDelta>> {
    deltas_on(db.client(), device_id).await
}

/// 推进本机游标到当前时刻（每个资源一条 `sync_cursor`，key 由 [`cursor_id`] 决定）。
pub async fn commit_cursors(db: &Db, device_id: &str, deltas: &[ResourceDelta]) -> Result<()> {
    commit_cursors_on(db.client(), device_id, deltas).await
}

/// 数据完整性体检（五项统计，一条请求五个语句）。
pub async fn integrity(db: &Db) -> Result<Integrity> {
    integrity_on(db.client()).await
}

async fn register_on(client: &Surreal<Any>, device_id: &str) -> Result<()> {
    client
        .query(UPSERT_DEVICE)
        .bind(("me", device_id.to_string()))
        .bind(("name", host_label(device_id)))
        .bind(("platform", platform_label()))
        .bind(("version", env!("CARGO_PKG_VERSION").to_string()))
        .await
        .context("登记设备失败（检查数据库连接与 sync_device schema）")?
        .check()
        .context("写入 sync_device 失败")?;
    Ok(())
}

async fn devices_on(client: &Surreal<Any>) -> Result<Vec<DeviceRow>> {
    let mut res = client
        .query(SELECT_DEVICES)
        .await
        .context("读取 sync_device 失败")?;
    Ok(res.take(0)?)
}

/// `device_id` 为空的历史行不算「其他设备」的写入：单用户 CLI 写入时都带 device_id，
/// 缺字段只可能是手工操作，不计入报告。
async fn deltas_on(client: &Surreal<Any>, device_id: &str) -> Result<Vec<ResourceDelta>> {
    let mut out = Vec::with_capacity(resources().len());
    for &resource in resources() {
        let since = cursor_on(client, device_id, resource).await?;
        let rows = others_count_on(client, device_id, resource, since).await?;
        out.push(ResourceDelta {
            resource,
            rows,
            since,
        });
    }
    Ok(out)
}

/// 四条 UPSERT 放在同一个请求里，共用同一个 `$at`：游标要么整体前移，要么整体不动。
/// `last_pushed_at` 不动——本期没有推送。
async fn commit_cursors_on(
    client: &Surreal<Any>,
    device_id: &str,
    deltas: &[ResourceDelta],
) -> Result<()> {
    if deltas.is_empty() {
        return Ok(());
    }
    let at = crate::db::now();
    let sql = (0..deltas.len())
        .map(cursor_upsert_sql)
        .collect::<Vec<_>>()
        .join("\n");
    let mut query = client
        .query(sql)
        .bind(("me", device_id.to_string()))
        .bind(("at", at));
    for (i, delta) in deltas.iter().enumerate() {
        query = query
            .bind((format!("key{i}"), cursor_id(device_id, delta.resource)))
            .bind((format!("res{i}"), delta.resource.to_string()));
    }
    query
        .await
        .context("推进 sync_cursor 失败")?
        .check()
        .context("写入 sync_cursor 失败")?;
    Ok(())
}

async fn integrity_on(client: &Surreal<Any>) -> Result<Integrity> {
    let mut res = client
        .query(INTEGRITY_SQL)
        .bind(("stale", stale_before(STALE_DAYS)))
        .await
        .context("完整性检查失败")?;
    let dup_reviews: Vec<CountRow> = res.take(0)?;
    let dup_notes: Vec<CountRow> = res.take(1)?;
    let active_sessions: Vec<CountRow> = res.take(2)?;
    let stale_active: Vec<CountRow> = res.take(3)?;
    let orphan_attempts: Vec<CountRow> = res.take(4)?;
    Ok(Integrity {
        dup_reviews: count_of(dup_reviews),
        dup_notes: count_of(dup_notes),
        active_sessions: count_of(active_sessions),
        stale_active: count_of(stale_active),
        orphan_attempts: count_of(orphan_attempts),
    })
}

/// 读某个资源的游标；没有就是 `None`（首同步 / 资源刚纳入同步范围）。
async fn cursor_on(
    client: &Surreal<Any>,
    device_id: &str,
    resource: &str,
) -> Result<Option<Datetime>> {
    let mut res = client
        .query(SELECT_CURSOR)
        .bind(("me", device_id.to_string()))
        .bind(("res", resource.to_string()))
        .await
        .context("读取 sync_cursor 失败")?;
    let rows: Vec<CursorRow> = res.take(0)?;
    Ok(rows.into_iter().next().map(|r| r.last_pulled_at))
}

/// 统计其他设备在 `since` 之后写入的行数。
async fn others_count_on(
    client: &Surreal<Any>,
    device_id: &str,
    resource: &str,
    since: Option<Datetime>,
) -> Result<i64> {
    let mut res = client
        .query(COUNT_DELTA)
        .bind(("res", resource.to_string()))
        .bind(("me", device_id.to_string()))
        .bind(("since", since))
        .await
        .context("统计增量失败")?;
    Ok(count_of(res.take(0)?))
}

/// `count() ... GROUP ALL` 在空结果集上可能返回空数组，取不到按 0 处理。
fn count_of(rows: Vec<CountRow>) -> i64 {
    rows.first().map(|r| r.n).unwrap_or(0)
}

/// `days` 天前的时刻
fn stale_before(days: i64) -> Datetime {
    (chrono::Utc::now() - chrono::Duration::try_days(days).expect("天数合法")).into()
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

/// 增量播报：首同步说明 + 每资源一行（全 0 时只留一句）
fn print_deltas(deltas: &[ResourceDelta], out: &mut impl Write) -> std::io::Result<()> {
    let missing: Vec<&str> = deltas
        .iter()
        .filter(|d| d.since.is_none())
        .map(|d| d.resource)
        .collect();
    if !deltas.is_empty() && missing.len() == deltas.len() {
        writeln!(out, "首次同步：已把当前存量记为基线。")?;
    } else if !missing.is_empty() {
        writeln!(out, "（{} 无游标，按存量统计）", missing.join(" / "))?;
    }
    if deltas.iter().all(|d| d.rows == 0) {
        writeln!(out, "自上次同步以来没有其他设备的新写入。")?;
        return Ok(());
    }
    for delta in deltas {
        writeln!(out, "{}", summarize_delta(delta.resource, delta.rows))?;
    }
    Ok(())
}

/// 体检播报：一行汇总 + 需要关注时的告警
fn print_integrity(report: &Integrity, out: &mut impl Write) -> std::io::Result<()> {
    writeln!(
        out,
        "体检：重复 review_item {} 组 · 重复 note {} 组 · 进行中会话 {} 个 · 无 session 的 attempt {} 条",
        report.dup_reviews, report.dup_notes, report.active_sessions, report.orphan_attempts
    )?;
    if report.dup_reviews > 0 {
        writeln!(
            out,
            "警告：review_item 出现 {} 组重复（唯一索引下应恒为 0，建议核查）",
            report.dup_reviews
        )?;
    }
    if report.dup_notes > 0 {
        writeln!(
            out,
            "警告：note 出现 {} 组重复（唯一索引下应恒为 0，建议核查）",
            report.dup_notes
        )?;
    }
    if report.stale_active > 0 {
        writeln!(
            out,
            "{} 个进行中会话超过 {STALE_DAYS} 天没动静，输入 resume 查看可续会话。",
            report.stale_active
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> Datetime {
        Datetime::from_timestamp(secs, 0).expect("合法时间戳")
    }

    fn delta(resource: &'static str, rows: i64, since: Option<Datetime>) -> ResourceDelta {
        ResourceDelta {
            resource,
            rows,
            since,
        }
    }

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

    #[test]
    fn fmt_ago_covers_every_band() {
        assert_eq!(fmt_ago(-5), "刚刚"); // 时钟漂移
        assert_eq!(fmt_ago(0), "刚刚");
        assert_eq!(fmt_ago(30), "刚刚");
        assert_eq!(fmt_ago(90), "1 分钟前");
        assert_eq!(fmt_ago(3599), "59 分钟前");
        assert_eq!(fmt_ago(3600), "1 小时前");
        assert_eq!(fmt_ago(7200), "2 小时前");
        assert_eq!(fmt_ago(86_399), "23 小时前");
        assert_eq!(fmt_ago(86_400), "1 天前");
        assert_eq!(fmt_ago(3 * 86_400), "3 天前");
    }

    #[test]
    fn summarize_delta_names_resource_and_count() {
        assert_eq!(summarize_delta("attempt", 3), "attempt：其他设备新增 3 条");
        assert_eq!(
            summarize_delta("review_item", 0),
            "review_item：其他设备新增 0 条"
        );
    }

    #[test]
    fn platform_label_is_never_empty() {
        let label = platform_label();
        assert!(!label.trim().is_empty());
        assert_eq!(label, std::env::consts::OS);
    }

    #[test]
    fn fmt_dt_is_utc_second_precision() {
        assert_eq!(fmt_dt(&at(0)), "1970-01-01T00:00:00Z");
        assert_eq!(fmt_dt(&at(1_800_000_000)), "2027-01-15T08:00:00Z");
    }

    #[test]
    fn count_of_treats_empty_group_all_as_zero() {
        assert_eq!(count_of(Vec::new()), 0);
        assert_eq!(count_of(vec![CountRow { n: 3 }]), 3);
    }

    #[test]
    fn print_deltas_reports_first_sync_and_empty_delta() {
        let mut buf = Vec::new();
        print_deltas(
            &[
                delta("attempt", 0, None),
                delta("note", 0, None),
                delta("review_item", 0, None),
                delta("practice_session", 0, None),
            ],
            &mut buf,
        )
        .expect("写入内存缓冲不会失败");
        let text = String::from_utf8(buf).expect("UTF-8");
        assert!(text.contains("首次同步：已把当前存量记为基线。"), "{text}");
        assert!(
            text.contains("自上次同步以来没有其他设备的新写入。"),
            "{text}"
        );
        assert!(!text.contains("attempt："), "{text}");
    }

    #[test]
    fn print_deltas_lists_every_resource_when_something_changed() {
        let since = at(1_800_000_000);
        let mut buf = Vec::new();
        print_deltas(
            &[
                delta("practice_session", 0, Some(since)),
                delta("attempt", 3, Some(since)),
                delta("review_item", 1, Some(since)),
                delta("note", 0, None),
            ],
            &mut buf,
        )
        .expect("写入内存缓冲不会失败");
        let text = String::from_utf8(buf).expect("UTF-8");
        assert!(!text.contains("首次同步"), "{text}");
        assert!(
            text.contains("（note 无游标，按存量统计）"),
            "部分资源缺游标要单独说明：{text}"
        );
        assert!(text.contains("attempt：其他设备新增 3 条"), "{text}");
        assert!(
            text.contains("practice_session：其他设备新增 0 条"),
            "有增量时每资源都要有行：{text}"
        );
    }

    #[test]
    fn print_integrity_summarizes_and_warns() {
        let mut buf = Vec::new();
        print_integrity(
            &Integrity {
                dup_reviews: 0,
                dup_notes: 0,
                active_sessions: 2,
                stale_active: 0,
                orphan_attempts: 5,
            },
            &mut buf,
        )
        .expect("写入内存缓冲不会失败");
        let text = String::from_utf8(buf).expect("UTF-8");
        assert!(text.contains("进行中会话 2 个"), "{text}");
        assert!(text.contains("无 session 的 attempt 5 条"), "{text}");
        assert!(!text.contains("警告"), "{text}");
        assert!(!text.contains("resume"), "{text}");

        let mut buf = Vec::new();
        print_integrity(
            &Integrity {
                dup_reviews: 2,
                dup_notes: 0,
                active_sessions: 1,
                stale_active: 1,
                orphan_attempts: 0,
            },
            &mut buf,
        )
        .expect("写入内存缓冲不会失败");
        let text = String::from_utf8(buf).expect("UTF-8");
        assert!(text.contains("警告：review_item 出现 2 组重复"), "{text}");
        assert!(!text.contains("警告：note"), "{text}");
        assert!(
            text.contains("输入 resume 查看可续会话"),
            "陈旧会话要给出续刷入口：{text}"
        );
    }
}

/// DB 层集成测试：内存引擎 + v2 schema，不连线上库（也不碰 `Db`，直接驱动 `*_on` 实现）。
#[cfg(test)]
mod db_tests {
    use super::*;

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
