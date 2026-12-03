//! 报告域：每资源游标与增量统计、用户数据完整性体检，以及两者的播报文案。
//!
//! 只读（游标推进除外）：`deltas` 不碰游标，`commit_cursors` 才把本机游标推到当前时刻；
//! 两者共用同一个 `$at`，四个资源不会互相错开。语义见父模块文档。

use std::io::Write;

use anyhow::{Context, Result};
use chrono::SecondsFormat;
use surrealdb::engine::any::Any;
use surrealdb::types::{Datetime, SurrealValue};
use surrealdb::Surreal;

use super::{cursor_id, resources};

/// 超过这么多天没动静的 active 会话算「陈旧」
const STALE_DAYS: i64 = 7;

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
pub(super) fn fmt_dt(at: &Datetime) -> String {
    (*at)
        .into_inner()
        .to_rfc3339_opts(SecondsFormat::Secs, true)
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

/// `device_id` 为空的历史行不算「其他设备」的写入：单用户 CLI 写入时都带 device_id，
/// 缺字段只可能是手工操作，不计入报告。
pub(super) async fn deltas_on(
    client: &Surreal<Any>,
    device_id: &str,
) -> Result<Vec<ResourceDelta>> {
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
pub(super) async fn commit_cursors_on(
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

pub(super) async fn integrity_on(client: &Surreal<Any>) -> Result<Integrity> {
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
pub(super) fn stale_before(days: i64) -> Datetime {
    (chrono::Utc::now() - chrono::Duration::try_days(days).expect("天数合法")).into()
}

/// 增量播报：首同步说明 + 每资源一行（全 0 时只留一句）
pub(super) fn print_deltas(deltas: &[ResourceDelta], out: &mut impl Write) -> std::io::Result<()> {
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
pub(super) fn print_integrity(report: &Integrity, out: &mut impl Write) -> std::io::Result<()> {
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
