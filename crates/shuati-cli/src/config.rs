use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// 本机凭据文件名（`login` 写入，`Config` 兜底读取）
pub const CREDENTIALS_FILE: &str = "credentials.env";

/// `~/.config/shuati/credentials.env`（拿不到 HOME 时 None）
pub fn credentials_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(Path::new(&home).join(".config/shuati").join(CREDENTIALS_FILE))
}

/// 解析 `.env` 风格文本：忽略空行与 `#` 注释，支持 `export ` 前缀与引号包裹。
pub fn parse_credentials(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let value = value.trim();
        let value = if (value.starts_with('"') && value.ends_with('"') && value.len() >= 2)
            || (value.starts_with('\'') && value.ends_with('\'') && value.len() >= 2)
        {
            &value[1..value.len() - 1]
        } else {
            value
        };
        out.push((key.to_string(), value.to_string()));
    }
    out
}

/// 读凭据文件（不存在/读不了返回空）
pub fn load_credentials(path: &Path) -> Vec<(String, String)> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_credentials(&text),
        Err(_) => Vec::new(),
    }
}

/// 默认设备 id：hostname
pub fn default_device_id() -> String {
    hostname::get()
        .map(|h| h.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "unknown-device".into())
}

/// 认证通道：root 账号走 `signin(Root)`，受限账号必须走 `signin(Database)`
/// （database 用户走 Root 通道会直接 "problem with authentication"）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    Root,
    Database,
    /// record access 用户（`DEFINE ACCESS … TYPE RECORD`）：多用户模式的默认通道
    Record,
}

impl AuthMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            AuthMode::Root => "root",
            AuthMode::Database => "database",
            AuthMode::Record => "record",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "root" | "" => Some(AuthMode::Root),
            "database" | "db" | "viewer" => Some(AuthMode::Database),
            "record" | "user" => Some(AuthMode::Record),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub url: String,
    pub ns: String,
    pub db: String,
    pub user: String,
    pub pass: String,
    pub device_id: String,
    pub auth: AuthMode,
    /// record access 的名字（`DEFINE ACCESS <name>`，默认 account）
    pub access: String,
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum ConfigError {
    #[error("缺少必填环境变量: {0}（设置 SHUATI_DB_USER / SHUATI_DB_PASS）")]
    Missing(String),
    #[error("SHUATI_DB_AUTH 只能是 root / database / record，实际是 {0:?}")]
    BadAuth(String),
}

impl Config {
    /// 从任意键值来源加载（生产用环境变量，测试注入 map）。
    pub fn load(get: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        Self::load_with(get, |_| None)
    }

    /// 加载并带兜底来源：`get`（环境变量）优先，取不到再看 `fallback`（本机凭据文件）。
    pub fn load_with(
        get: impl Fn(&str) -> Option<String>,
        fallback: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        let read = |key: &str| -> Option<String> {
            get(key)
                .filter(|v| !v.is_empty())
                .or_else(|| fallback(key).filter(|v| !v.is_empty()))
        };
        let need = |key: &str| -> Result<String, ConfigError> {
            read(key).ok_or_else(|| ConfigError::Missing(key.into()))
        };
        Ok(Config {
            url: read("SHUATI_DB_URL").unwrap_or_else(|| "ws://127.0.0.1:8000".into()),
            ns: read("SHUATI_DB_NS").unwrap_or_else(|| "shuati".into()),
            db: read("SHUATI_DB_DB").unwrap_or_else(|| "main".into()),
            user: need("SHUATI_DB_USER")?,
            pass: need("SHUATI_DB_PASS")?,
            device_id: read("SHUATI_DEVICE_ID").unwrap_or_else(default_device_id),
            auth: {
                let raw = read("SHUATI_DB_AUTH").unwrap_or_default();
                AuthMode::parse(&raw).ok_or(ConfigError::BadAuth(raw))?
            },
            access: read("SHUATI_DB_ACCESS").unwrap_or_else(|| "account".into()),
        })
    }

    pub fn from_env() -> Result<Self, ConfigError> {
        // 先尝试 ./.env 与 ~/.config/shuati/.env，再读进程环境
        let _ = dotenvy::dotenv();
        if let Some(home) = std::env::var_os("HOME") {
            let _ = dotenvy::from_path(std::path::Path::new(&home).join(".config/shuati/.env"));
        }
        // 环境变量（含 .env 落进来的）优先；取不到再看 `login` 写的本机凭据
        let creds: HashMap<String, String> = credentials_path()
            .map(|p| load_credentials(&p))
            .unwrap_or_default()
            .into_iter()
            .collect();
        Self::load_with(|k| std::env::var(k).ok(), |k| creds.get(k).cloned())
    }
}

/// 测试用：从 map 构造
pub fn from_map(map: HashMap<String, String>) -> impl Fn(&str) -> Option<String> {
    move |k: &str| map.get(k).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn missing_user_pass_is_explicit_error() {
        let e = Config::load(from_map(env(&[]))).unwrap_err();
        assert!(matches!(e, ConfigError::Missing(k) if k == "SHUATI_DB_USER"));
    }

    #[test]
    fn loads_with_defaults() {
        let c = Config::load(from_map(env(&[
            ("SHUATI_DB_USER", "me"),
            ("SHUATI_DB_PASS", "secret"),
        ])))
        .unwrap();
        assert_eq!(c.url, "ws://127.0.0.1:8000");
        assert_eq!(c.ns, "shuati");
        assert_eq!(c.db, "main");
        assert!(!c.device_id.is_empty());
    }

    #[test]
    fn record_auth_mode_and_access_name() {
        let c = Config::load(from_map(env(&[
            ("SHUATI_DB_USER", "alice"),
            ("SHUATI_DB_PASS", "pw"),
            ("SHUATI_DB_AUTH", "record"),
        ])))
        .unwrap();
        assert_eq!(c.auth, AuthMode::Record);
        assert_eq!(c.access, "account", "access 默认 account");
        assert_eq!(c.auth.as_str(), "record");

        let c = Config::load(from_map(env(&[
            ("SHUATI_DB_USER", "alice"),
            ("SHUATI_DB_PASS", "pw"),
            ("SHUATI_DB_AUTH", "user"),
            ("SHUATI_DB_ACCESS", "member"),
        ])))
        .unwrap();
        assert_eq!(c.auth, AuthMode::Record, "user 是 record 的别名");
        assert_eq!(c.access, "member");
    }

    #[test]
    fn load_with_falls_back_to_credentials_file_values() {
        // 环境变量优先；缺的字段由凭据文件兜底（login 写下的那组）
        let creds = env(&[
            ("SHUATI_DB_USER", "file-user"),
            ("SHUATI_DB_PASS", "file-pass"),
            ("SHUATI_DB_AUTH", "record"),
            ("SHUATI_DB_ACCESS", "account"),
        ]);
        let c = Config::load_with(|_| None, from_map(creds)).unwrap();
        assert_eq!(c.user, "file-user");
        assert_eq!(c.auth, AuthMode::Record);

        // 环境变量覆盖文件里的同名项
        let c = Config::load_with(
            from_map(env(&[("SHUATI_DB_USER", "env-user")])),
            from_map(env(&[
                ("SHUATI_DB_USER", "file-user"),
                ("SHUATI_DB_PASS", "file-pass"),
            ])),
        )
        .unwrap();
        assert_eq!(c.user, "env-user", "环境变量优先");
        assert_eq!(c.pass, "file-pass", "缺失项由文件兜底");
    }

    #[test]
    fn auth_defaults_to_root_and_accepts_database() {
        let c = Config::load(from_map(env(&[
            ("SHUATI_DB_USER", "me"),
            ("SHUATI_DB_PASS", "secret"),
        ])))
        .unwrap();
        assert_eq!(c.auth, AuthMode::Root, "缺省必须是 root，保持既有行为");

        for raw in ["database", "Db", "viewer", " VIEWER "] {
            let c = Config::load(from_map(env(&[
                ("SHUATI_DB_USER", "me"),
                ("SHUATI_DB_PASS", "secret"),
                ("SHUATI_DB_AUTH", raw),
            ])))
            .unwrap();
            assert_eq!(c.auth, AuthMode::Database, "{raw}");
        }

        let e = Config::load(from_map(env(&[
            ("SHUATI_DB_USER", "me"),
            ("SHUATI_DB_PASS", "secret"),
            ("SHUATI_DB_AUTH", "editor"),
        ])))
        .unwrap_err();
        assert!(matches!(e, ConfigError::BadAuth(v) if v == "editor"));
    }

    #[test]
    fn empty_user_counts_as_missing() {
        let e = Config::load(from_map(env(&[
            ("SHUATI_DB_USER", ""),
            ("SHUATI_DB_PASS", "x"),
        ])))
        .unwrap_err();
        assert!(matches!(e, ConfigError::Missing(_)));
    }
}
