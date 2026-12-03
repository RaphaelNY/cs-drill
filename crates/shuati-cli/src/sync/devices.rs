//! 设备域：设备登记行、登记语句、设备列表，以及本机名 / 平台标签。
//!
//! 每次 `sync` 都会先登记一次（幂等），再由报告层统计增量；设备行本身只读。

use anyhow::{Context, Result};
use surrealdb::engine::any::Any;
use surrealdb::types::{Datetime, SurrealValue};
use surrealdb::Surreal;

use crate::db::Db;

/// 设备登记行。`id` 是记录的 key（即 device_id 本身），便于和本机 device_id 直接比较。
#[derive(Debug, Clone, SurrealValue)]
pub struct DeviceRow {
    pub id: String,
    pub device_name: String,
    pub platform: String,
    pub last_seen_at: Datetime,
}

/// 平台标签：通常就是 `std::env::consts::OS`（`macos` / `linux` / `windows` …）。
pub fn platform_label() -> String {
    match std::env::consts::OS {
        "" => "unknown".into(),
        other => other.into(),
    }
}

/// 本机名：hostname（取不到或为空时退回 device_id）
pub(super) fn host_label(device_id: &str) -> String {
    hostname::get()
        .map(|h| h.to_string_lossy().into_owned())
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| device_id.to_string())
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

// ---------------------------------------------------------------- DB 层

/// 登记（或刷新）本机设备。每次 `sync` 都会调用，幂等。
pub async fn register_device(db: &Db, device_id: &str) -> Result<()> {
    register_on(db.client(), device_id).await
}

/// 全部已登记设备，按 `last_seen_at` 倒序（本机刚登记过，通常在最前）。
pub async fn devices(db: &Db) -> Result<Vec<DeviceRow>> {
    devices_on(db.client()).await
}

pub(super) async fn register_on(client: &Surreal<Any>, device_id: &str) -> Result<()> {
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

pub(super) async fn devices_on(client: &Surreal<Any>) -> Result<Vec<DeviceRow>> {
    let mut res = client
        .query(SELECT_DEVICES)
        .await
        .context("读取 sync_device 失败")?;
    Ok(res.take(0)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_label_is_never_empty() {
        let label = platform_label();
        assert!(!label.trim().is_empty());
        assert_eq!(label, std::env::consts::OS);
    }
}
