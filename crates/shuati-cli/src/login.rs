//! 登录/登出/身份查看：把凭据存到本机 `~/.config/shuati/credentials.env`（0600）。
//!
//! # 为什么需要
//! 之前每次都要 `export SHUATI_DB_USER/PASS`（或手写 `.env`），换终端就重来一遍。
//! `login` 把凭据写到用户配置目录、权限 600、格式与 `SHUATI_*` 环境变量一致；
//! 之后 `Config::from_env` 在没有环境变量时自动回落到这个文件。
//!
//! # 优先级
//! 进程环境 > `.env`（dotenvy 会写进环境）> `credentials.env`。
//! 所以 CI 里用环境变量覆盖、本机用 `login` 存一次，两种用法不打架。
//!
//! # 安全边界
//! - 密码只落盘到 600 的文件，不进日志、不回显（TTY 下关 echo 读密码）。
//! - 文件内容就是 `SHUATI_DB_*` 赋值，和 `.env` 同构，方便人工检查/迁移。
//! - 这不是"多用户账号系统"：库里仍是同一个库账号，登录只是本机凭据管理。

use crate::config::{credentials_path, AuthMode, Config};
use anyhow::{Context, Result};
use std::io::{BufRead, Write};
use std::path::Path;

/// 写凭据文件：目录 700、文件 600；先写临时文件再 rename，避免写一半留下坏文件。
#[allow(clippy::too_many_arguments)] // 一条连接配置就是这些字段，拆结构体只是把参数换个地方
pub fn save_credentials(
    path: &Path,
    url: &str,
    ns: &str,
    db: &str,
    user: &str,
    pass: &str,
    auth: AuthMode,
    access: &str,
) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("创建配置目录失败：{}", dir.display()))?;
        set_mode(dir, 0o700)?;
    }
    let body = format!(
        "# shuati 凭据（由 `shuati login` 生成）\n\
         # 权限应为 600；不要提交进版本库。\n\
         SHUATI_DB_URL={url}\n\
         SHUATI_DB_NS={ns}\n\
         SHUATI_DB_DB={db}\n\
         SHUATI_DB_USER={user}\n\
         SHUATI_DB_PASS={pass}\n\
         SHUATI_DB_AUTH={}\n\
         SHUATI_DB_ACCESS={access}\n",
        auth.as_str()
    );
    let tmp = path.with_extension("env.tmp");
    std::fs::write(&tmp, body).with_context(|| format!("写临时文件失败：{}", tmp.display()))?;
    set_mode(&tmp, 0o600)?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("写入凭据失败：{}", path.display()))?;
    Ok(())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(mode);
    std::fs::set_permissions(path, perms)
        .with_context(|| format!("设置权限失败：{}", path.display()))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

/// 删除凭据文件；不存在也算成功（幂等）。
pub fn clear_credentials(path: &Path) -> Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("删除凭据失败：{}", path.display())),
    }
}

/// 当前文件的权限位（用于 whoami 提示；拿不到返回 None）
pub fn file_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).ok().map(|m| m.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// 连接验证：拿这份配置真连一次并跑一条最轻的查询。
pub async fn verify(cfg: &Config) -> Result<()> {
    let db = crate::db::connect(&cfg.url, &cfg.ns, &cfg.db, &cfg.user, &cfg.pass, cfg.auth, &cfg.access)
        .await
        .context("连接或认证失败")?;
    let _: Option<i64> = db
        .client()
        .query("RETURN 1")
        .await
        .context("认证通过但查询失败（检查库权限）")?
        .take(0)
        .context("返回结果解析失败")?;
    Ok(())
}

/// 读一行输入（不带提示），EOF 返回 `None`
fn read_line(input: &mut impl BufRead) -> Result<Option<String>> {
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    Ok(Some(line.trim_end_matches(['\r', '\n']).to_string()))
}

/// 读一行输入，空行取默认值
fn prompt(
    input: &mut impl BufRead,
    out: &mut impl Write,
    label: &str,
    default: &str,
) -> Result<Option<String>> {
    if default.is_empty() {
        write!(out, "  {label}: ")?;
    } else {
        write!(out, "  {label} [{default}]: ")?;
    }
    out.flush()?;
    match read_line(input)? {
        Some(v) if v.trim().is_empty() => Ok(Some(default.to_string())),
        Some(v) => Ok(Some(v.trim().to_string())),
        None => Ok(None),
    }
}

/// `login`：交互式收集连接信息 → 验证 → 落盘。
///
/// `verify_fn` 是异步的：生产传 [`verify`]，测试注入一个立即返回的 future（不真连库）。
pub async fn login_flow<F, Fut>(
    input: &mut impl BufRead,
    out: &mut impl Write,
    verify_fn: F,
) -> Result<()>
where
    F: FnOnce(Config) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let Some(path) = credentials_path() else {
        writeln!(out, "找不到 HOME，无法定位凭据文件；请改用环境变量。")?;
        return Ok(());
    };
    writeln!(out, "\n{}", crate::ui::rule_line("登录", "写本机凭据", crate::ui::terminal_width().min(78)))?;
    writeln!(
        out,
        "  {}",
        crate::ui::paint(
            crate::ui::Tone::Dim,
            "凭据存到 ~/.config/shuati/credentials.env（600），环境变量仍可覆盖"
        )
    )?;

    let Some(url) = prompt(input, out, "连接地址", "ws://127.0.0.1:8000")? else {
        return Ok(());
    };
    let Some(ns) = prompt(input, out, "namespace", "shuati")? else {
        return Ok(());
    };
    let Some(db) = prompt(input, out, "database", "main")? else {
        return Ok(());
    };
    let Some(user) = prompt(input, out, "用户名", "")? else {
        return Ok(());
    };
    if user.is_empty() {
        writeln!(out, "用户名不能为空，已取消。")?;
        return Ok(());
    }
    let Some(auth_raw) = prompt(input, out, "认证方式（root/database/record）", "record")? else {
        return Ok(());
    };
    let auth = match auth_raw.to_ascii_lowercase().as_str() {
        "root" => AuthMode::Root,
        "database" | "db" => AuthMode::Database,
        "record" | "user" => AuthMode::Record,
        other => {
            writeln!(out, "认证方式只能是 root / database / record，实际 {other:?}，已取消。")?;
            return Ok(());
        }
    };
    let access = if auth == AuthMode::Record {
        let Some(v) = prompt(input, out, "access 方法名（默认 account，不是用户名）", "account")? else {
            return Ok(());
        };
        v
    } else {
        "account".to_string()
    };
    // 密码：TTY 下关 echo 读；读不到就提示用环境变量
    let Some(pass) = read_password(input, out)? else {
        return Ok(());
    };
    if pass.is_empty() {
        writeln!(out, "密码为空，已取消。")?;
        return Ok(());
    }

    let cfg = Config {
        url: url.clone(),
        ns: ns.clone(),
        db: db.clone(),
        user: user.clone(),
        pass: pass.clone(),
        device_id: crate::config::default_device_id(),
        auth,
        access: access.clone(),
    };
    write!(out, "  验证连接… ")?;
    out.flush()?;
    match verify_fn(cfg.clone()).await {
        Ok(()) => {
            writeln!(out, "{}", crate::ui::paint(crate::ui::Tone::Ok, "通过"))?;
            save_credentials(&path, &url, &ns, &db, &user, &pass, auth, &access)?;
            writeln!(
                out,
                "{}",
                crate::ui::paint(
                    crate::ui::Tone::Ok,
                    &format!("已保存到 {}", path.display())
                )
            )?;
            writeln!(
                out,
                "{}",
                crate::ui::paint(
                    crate::ui::Tone::Dim,
                    "下次直接运行 shuati 即可；whoami 看当前身份，logout 清除。"
                )
            )?;
        }
        Err(e) => {
            writeln!(out, "{}", crate::ui::paint(crate::ui::Tone::Bad, "失败"))?;
            writeln!(out, "  {e:#}")?;
            writeln!(out, "  凭据没有保存。检查地址/账号/密码后重试。")?;
        }
    }
    Ok(())
}

/// `register`：record access 注册新用户 → 登录 → 落盘。
pub async fn register_flow<F>(
    input: &mut impl BufRead,
    out: &mut impl Write,
    signup_fn: F,
    verify_after: bool,
) -> Result<()>
where
    F: FnOnce(&str, &str, &str, &str, &str, &str) -> Result<()>,
{
    let Some(path) = credentials_path() else {
        writeln!(out, "找不到 HOME，无法定位凭据文件。")?;
        return Ok(());
    };
    writeln!(
        out,
        "\n{}",
        crate::ui::rule_line("注册", "创建 record 用户", crate::ui::terminal_width().min(78))
    )?;
    writeln!(
        out,
        "  {}",
        crate::ui::paint(
            crate::ui::Tone::Dim,
            "用户存在库里的 user 表（口令 argon2 哈希）；注册后用它登录，只看到自己的记录"
        )
    )?;
    let Some(url) = prompt(input, out, "连接地址", "ws://127.0.0.1:8000")? else {
        return Ok(());
    };
    let Some(ns) = prompt(input, out, "namespace", "shuati")? else {
        return Ok(());
    };
    let Some(db) = prompt(input, out, "database", "main")? else {
        return Ok(());
    };
    let Some(access) = prompt(input, out, "access 方法名（默认 account，不是用户名）", "account")? else {
        return Ok(());
    };
    let Some(user) = prompt(input, out, "用户名", "")? else {
        return Ok(());
    };
    if user.is_empty() {
        writeln!(out, "用户名不能为空，已取消。")?;
        return Ok(());
    }
    let Some(pass) = read_password(input, out)? else {
        return Ok(());
    };
    if pass.is_empty() {
        writeln!(out, "密码为空，已取消。")?;
        return Ok(());
    }
    let Some(again) = read_password(input, out)? else {
        return Ok(());
    };
    if again != pass {
        writeln!(out, "{}", crate::ui::paint(crate::ui::Tone::Bad, "两次密码不一致，已取消。"))?;
        return Ok(());
    }

    write!(out, "  注册… ")?;
    out.flush()?;
    match signup_fn(&url, &ns, &db, &access, &user, &pass) {
        Ok(()) => {
            writeln!(out, "{}", crate::ui::paint(crate::ui::Tone::Ok, "成功"))?;
            let cfg = Config {
                url: url.clone(),
                ns: ns.clone(),
                db: db.clone(),
                user: user.clone(),
                pass: pass.clone(),
                device_id: crate::config::default_device_id(),
                auth: AuthMode::Record,
                access: access.clone(),
            };
            write!(out, "  验证登录… ")?;
            out.flush()?;
            let checked = if verify_after {
                verify(&cfg).await
            } else {
                Ok(())
            };
            match checked {
                Ok(()) => {
                    writeln!(out, "{}", crate::ui::paint(crate::ui::Tone::Ok, "通过"))?;
                    save_credentials(
                        &path, &url, &ns, &db, &user, &pass, AuthMode::Record, &access,
                    )?;
                    writeln!(
                        out,
                        "{}",
                        crate::ui::paint(
                            crate::ui::Tone::Ok,
                            &format!("已注册并保存到 {}", path.display())
                        )
                    )?;
                }
                Err(e) => {
                    writeln!(out, "{} {e:#}", crate::ui::paint(crate::ui::Tone::Bad, "失败"))?;
                    writeln!(out, "  用户已创建，但登录验证没通过，凭据未保存。")?;
                }
            }
        }
        Err(e) => {
            writeln!(out, "{}", crate::ui::paint(crate::ui::Tone::Bad, "失败"))?;
            writeln!(out, "  {e:#}")?;
            if let Some(hint) = register_error_hint(&e, &access) {
                writeln!(
                    out,
                    "  {}",
                    crate::ui::paint(crate::ui::Tone::Warn, &hint)
                )?;
            }
        }
    }
    Ok(())
}

/// 把注册失败翻译成"下一步该干嘛"：access 填错是本项目最容易踩的一步。
fn register_error_hint(err: &anyhow::Error, access: &str) -> Option<String> {
    let text = format!("{err:#}");
    if text.contains("access method does not exist") {
        Some(format!(
            "库里没有名为 {access:?} 的 access 方法。这一项要填 `DEFINE ACCESS` 的名字（本项目叫 account），\
             不是用户名；access 名直接回车用默认值，用户名在下一项填。"
        ))
    } else if text.contains("already exists") || text.contains("idx_user_username") {
        Some("这个用户名已被注册：换一个名字，或用 login 登录已有账号。".to_string())
    } else if text.contains("problem with authentication") {
        Some("认证被拒绝：确认用户名/密码，或先让管理员 root 跑一遍 `migrate`（应用 0004）。".to_string())
    } else {
        None
    }
}

/// `logout`：删凭据文件。
pub fn logout_flow(out: &mut impl Write) -> Result<()> {
    let Some(path) = credentials_path() else {
        writeln!(out, "找不到 HOME，无从删除。")?;
        return Ok(());
    };
    let removed = clear_credentials(&path)?;
    if removed {
        writeln!(
            out,
            "{}",
            crate::ui::paint(
                crate::ui::Tone::Ok,
                &format!("已删除 {}", path.display())
            )
        )?;
        writeln!(out, "之后需要环境变量或重新 login 才能连库。")?;
    } else {
        writeln!(out, "本机没有保存过凭据（{} 不存在）。", path.display())?;
    }
    Ok(())
}

/// `whoami`：当前身份与凭据来源。
pub fn whoami_flow(cfg: &Config, out: &mut impl Write) -> Result<()> {
    let path = credentials_path();
    let file_exists = path.as_ref().map(|p| p.exists()).unwrap_or(false);
    writeln!(out)?;
    crate::ui::rule(out, "whoami", "")?;
    let kv = |out: &mut dyn Write, k: &str, v: &str| -> Result<()> {
        writeln!(
            out,
            "  {} {}",
            crate::ui::paint(crate::ui::Tone::Dim, &crate::ui::pad_display(k, 10)),
            v
        )?;
        Ok(())
    };
    kv(out, "连接", &format!("{} / {}", cfg.ns, cfg.db))?;
    kv(out, "地址", &cfg.url)?;
    kv(out, "账号", &cfg.user)?;
    kv(
        out,
        "认证",
        &if cfg.auth == AuthMode::Record {
            format!("record（access={}）", cfg.access)
        } else {
            cfg.auth.as_str().to_string()
        },
    )?;
    kv(out, "设备", &cfg.device_id)?;
    let env_user = std::env::var("SHUATI_DB_USER").ok().filter(|v| !v.is_empty());
    let source = match env_user {
        Some(_) => "环境变量（优先于凭据文件）".to_string(),
        None if file_exists => path
            .as_ref()
            .map(|p| format!("凭据文件 {}", p.display()))
            .unwrap_or_default(),
        None => "环境变量 / .env".to_string(),
    };
    kv(out, "凭据来源", &source)?;
    if let (Some(p), Some(mode)) = (path.as_ref(), path.as_ref().and_then(|p| file_mode(p))) {
        if mode & 0o077 != 0 {
            writeln!(
                out,
                "  {}",
                crate::ui::paint(
                    crate::ui::Tone::Warn,
                    &format!("警告：{} 权限是 {:o}，建议 chmod 600", p.display(), mode)
                )
            )?;
        }
    }
    Ok(())
}

/// 读密码：优先 `/dev/tty` 关 echo；没有 TTY（管道/CI/测试）则从给定的 reader 读一行。
fn read_password(input: &mut impl BufRead, out: &mut impl Write) -> Result<Option<String>> {
    write!(out, "  密码（不回显）: ")?;
    out.flush()?;
    #[cfg(unix)]
    if let Some(v) = read_password_tty()? {
        writeln!(out)?;
        return Ok(Some(v));
    }
    // 没有可用 TTY：从调用方的 reader 读（管道里会回显，提示用户可用环境变量规避）
    let Some(pass) = read_line(input)? else {
        return Ok(None);
    };
    writeln!(
        out,
        "{}",
        crate::ui::paint(
            crate::ui::Tone::Dim,
            "（当前不是终端，密码会回显；可改用 SHUATI_DB_PASS 环境变量）"
        )
    )?;
    Ok(Some(pass))
}

#[cfg(unix)]
fn read_password_tty() -> Result<Option<String>> {
    use std::fs::OpenOptions;
    use std::io::BufRead;
    use std::os::unix::io::AsRawFd;

    let Ok(tty) = OpenOptions::new().read(true).write(true).open("/dev/tty") else {
        return Ok(None);
    };
    let fd = tty.as_raw_fd();
    // SAFETY: termios 结构由内核填写；读失败就放弃关 echo 的路径。
    unsafe {
        let mut term: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut term) != 0 {
            return Ok(None);
        }
        let orig = term;
        term.c_lflag &= !libc::ECHO;
        if libc::tcsetattr(fd, libc::TCSANOW, &term) != 0 {
            return Ok(None);
        }
        let mut reader = std::io::BufReader::new(tty);
        let mut line = String::new();
        let read = reader.read_line(&mut line);
        // 无论读成功与否都要恢复回显
        libc::tcsetattr(fd, libc::TCSANOW, &orig);
        read?;
        if line.is_empty() {
            return Ok(None);
        }
        Ok(Some(line.trim_end_matches(['\r', '\n']).to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 两个用例都会改 HOME，必须串行（并行会互相踩到对方的目录）
    static ENV_LOCK: Mutex<()> = Mutex::new(());
    use crate::config::{load_credentials, parse_credentials, CREDENTIALS_FILE};
    use std::io::Cursor;

    #[test]
    fn parse_credentials_handles_comments_quotes_and_export() {
        let text = "# 注释\n\nSHUATI_DB_USER=alice\nexport SHUATI_DB_PASS=\"p=a#ss\"\n\
                    SHUATI_DB_NS='shuati'\nbad line without equals\nSHUATI_DB_DB=main\n";
        let rows = parse_credentials(text);
        assert_eq!(
            rows,
            vec![
                ("SHUATI_DB_USER".to_string(), "alice".to_string()),
                ("SHUATI_DB_PASS".to_string(), "p=a#ss".to_string()),
                ("SHUATI_DB_NS".to_string(), "shuati".to_string()),
                ("SHUATI_DB_DB".to_string(), "main".to_string()),
            ]
        );
    }

    #[test]
    fn save_load_and_clear_roundtrip_with_600_permissions() {
        let dir = std::env::temp_dir().join(format!("shuati-login-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(CREDENTIALS_FILE);

        save_credentials(
            &path,
            "wss://example.test",
            "ns",
            "db",
            "alice",
            "s3cret",
            AuthMode::Database,
            "account",
        )
        .expect("保存");

        let rows = load_credentials(&path);
        assert!(rows.contains(&("SHUATI_DB_USER".into(), "alice".into())));
        assert!(rows.contains(&("SHUATI_DB_PASS".into(), "s3cret".into())));
        assert!(rows.contains(&("SHUATI_DB_AUTH".into(), "database".into())));
        #[cfg(unix)]
        assert_eq!(file_mode(&path), Some(0o600), "凭据文件必须是 600");

        assert!(clear_credentials(&path).expect("删除"));
        assert!(!clear_credentials(&path).expect("再删一次也成功"));
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_loads_empty() {
        let path = std::env::temp_dir().join("shuati-credentials-not-there.env");
        let _ = std::fs::remove_file(&path);
        assert!(load_credentials(&path).is_empty());
    }

    #[test]
    fn login_flow_saves_after_successful_verify() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // 用 HOME 指到一个临时目录，验证落盘路径与内容
        let home = std::env::temp_dir().join(format!("shuati-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("建 HOME");
        std::env::set_var("HOME", &home);

        // 非 TTY 下密码走同一个 reader：把密码行接在表单后面
        let mut input = Cursor::new(b"wss://example.test\n\ntestdb\nalice\nroot\npw\n".to_vec());
        let mut out = Vec::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("运行时");
        rt.block_on(login_flow(&mut input, &mut out, |_cfg| async { Ok(()) }))
            .expect("登录流程");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("已保存"), "{text}");

        let path = home.join(".config/shuati/credentials.env");
        let rows = load_credentials(&path);
        assert!(rows.contains(&("SHUATI_DB_USER".into(), "alice".into())));
        assert!(rows.contains(&("SHUATI_DB_DB".into(), "testdb".into())));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn register_error_hint_explains_bad_access_name() {
        let err = anyhow::anyhow!("The access method does not exist");
        let hint = register_error_hint(&err, "bob").expect("应给提示");
        assert!(hint.contains("account"), "{hint}");
        assert!(hint.contains("bob"), "要回显用户填错的值：{hint}");

        let dup = anyhow::anyhow!("Database index `idx_user_username` already contains 'alice'");
        assert!(register_error_hint(&dup, "account").expect("应给提示").contains("已被注册"));

        let other = anyhow::anyhow!("connection refused");
        assert!(register_error_hint(&other, "account").is_none(), "其它错误不瞎猜");
    }

    #[test]
    fn register_flow_saves_record_credentials_after_verify() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("shuati-reg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("建 HOME");
        std::env::set_var("HOME", &home);

        // url/ns/db/access 四个空行取默认，然后用户名、密码、再输一次
        let mut input = Cursor::new(b"\n\n\n\nalice\npw-1\npw-1\n".to_vec());
        let mut out = Vec::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("运行时");
        let mut called: Option<(String, String, String, String, String)> = None;
        rt.block_on(register_flow(
            &mut input,
            &mut out,
            |url: &str,
             ns: &str,
             db: &str,
             access: &str,
             user: &str,
             pass: &str|
             -> anyhow::Result<()> {
                called = Some((
                    url.to_string(),
                    ns.to_string(),
                    db.to_string(),
                    access.to_string(),
                    user.to_string(),
                ));
                assert_eq!(pass, "pw-1");
                Ok(())
            },
            false,
        ))
        .expect("注册流程");
        let call = called.expect("应调用 signup");
        assert_eq!(call.3, "account", "access 默认 account");
        assert_eq!(call.4, "alice");

        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("已注册并保存"), "{text}");
        let path = home.join(".config/shuati/credentials.env");
        let rows = load_credentials(&path);
        assert!(rows.contains(&("SHUATI_DB_AUTH".into(), "record".into())));
        assert!(rows.contains(&("SHUATI_DB_ACCESS".into(), "account".into())));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn register_flow_rejects_mismatched_passwords() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("shuati-reg2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("建 HOME");
        std::env::set_var("HOME", &home);
        // url/ns/db/access 四个空行取默认，然后用户名、密码、第二次密码
        let mut input = Cursor::new(b"\n\n\n\nalice\npw-1\npw-2\n".to_vec());
        let mut out = Vec::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("运行时");
        rt.block_on(register_flow(
            &mut input,
            &mut out,
            |_u: &str, _n: &str, _d: &str, _a: &str, _user: &str, _p: &str| {
                panic!("两次密码不一致时不该调用 signup")
            },
            false,
        ))
        .expect("注册流程");
        assert!(
            String::from_utf8(out).unwrap().contains("两次密码不一致"),
            "应提示两次密码不一致"
        );
        assert!(!home.join(".config/shuati/credentials.env").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn login_flow_does_not_save_when_verify_fails() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("shuati-home-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("建 HOME");
        std::env::set_var("HOME", &home);
        let mut input = Cursor::new(b"wss://x\n\nn\nalice\nroot\npw\n".to_vec());
        let mut out = Vec::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("运行时");
        rt.block_on(login_flow(&mut input, &mut out, |_cfg| async {
            anyhow::bail!("连不上")
        }))
        .expect("登录流程");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("失败"), "{text}");
        assert!(
            !home.join(".config/shuati/credentials.env").exists(),
            "验证失败不能落盘"
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}
