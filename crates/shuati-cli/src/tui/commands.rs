//! TUI 里的命令目录与执行器（`:` 面板用）。
//!
//! 原则：**不重写业务逻辑**。能在 `lib` 里找到 `flow` 的命令一律直接调用原函数，
//! 把输出收进 `Vec<u8>`；TUI 只多一层「白名单 + 只读约束」，避免在面板里误触发写操作。

use crate::config::Config;
use crate::db::Db;
use crate::ui;
use crate::{dup, login, migrate, note, paper, retag, search, stats, sync};
use anyhow::Result;
use std::io::Write;

/// 一条命令的元信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    /// 命令词
    pub name: &'static str,
    /// 直接执行时用的完整用法串
    pub usage: &'static str,
    /// 面板里显示的说明
    pub desc: &'static str,
    /// 只读命令才能在 TUI 里执行
    pub runnable: bool,
}

const fn spec(name: &'static str, usage: &'static str, desc: &'static str, runnable: bool) -> CommandSpec {
    CommandSpec {
        name,
        usage,
        desc,
        runnable,
    }
}

/// TUI 命令目录（顺序即面板里的展示顺序）。
pub const CATALOG: &[CommandSpec] = &[
    spec("stats", "stats", "统计面板：题库 / 作答 / 复习 / 错题 / 套卷", true),
    spec("modules", "modules", "模块与题量", true),
    spec("papers", "papers", "套卷列表（可加关键词）", true),
    spec("notes", "notes", "笔记与收藏", true),
    spec("fav", "fav", "只看收藏", true),
    spec("search", "search ", "按题干 / 标签检索", true),
    spec("whoami", "whoami", "当前身份与凭据来源", true),
    spec("dups", "dups all", "重复题合并计划（只读）", true),
    spec("migrate", "migrate status", "schema 迁移状态（只读）", true),
    spec("retag", "retag", "含图标签回填预览（只读）", true),
    spec("sync", "sync status", "跨设备同步状态（只读）", true),
    spec("wrong", "wrong", "错题本：按 w 打开表格屏", false),
    spec("practice", "practice", "开练（回车进答题屏）", false),
    spec("review", "review", "到期复习（S3 接进全屏）", false),
    spec("random", "random", "无限随机（S3 接进全屏）", false),
    spec("paper", "paper", "开卷（S3 接进全屏）", false),
    spec("resume", "resume", "断点续刷（S3 接进全屏）", false),
    spec("login", "login", "登录（回行内模式执行）", false),
];

/// 按关键词过滤目录：名字或说明包含即命中（大小写不敏感）。
pub fn filter(query: &str) -> Vec<&'static CommandSpec> {
    let needle = query.trim().to_lowercase();
    CATALOG
        .iter()
        .filter(|item| {
            needle.is_empty()
                || item.name.to_lowercase().contains(&needle)
                || item.desc.to_lowercase().contains(&needle)
        })
        .collect()
}

/// 命令名 → 目录项。
pub fn lookup(name: &str) -> Option<&'static CommandSpec> {
    CATALOG.iter().find(|item| item.name == name)
}

/// 执行一条命令行，返回要显示在输出面板里的文本。
///
/// 白名单之外的命令、以及写操作，一律返回说明性文本而不是执行——面板里没有确认框，
/// 宁可不做，也不能在用户按回车时默默改库。
pub async fn run_line(db: &Db, cfg: &Config, line: &str) -> Result<String> {
    let line = line.trim();
    let (name, rest) = match line.find(char::is_whitespace) {
        Some(pos) => (&line[..pos], line[pos..].trim()),
        None => (line, ""),
    };
    let args: Vec<String> = rest.split_whitespace().map(str::to_string).collect();

    let mut buf: Vec<u8> = Vec::new();
    // 捕获期间关掉 ANSI 着色：面板按纯文本渲染，颜色交给我们自己的样式层。
    ui::set_color_override(Some(false));
    let result = dispatch(db, cfg, name, &args, &mut buf).await;
    ui::set_color_override(None);

    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if let Err(error) = result {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("命令失败：{error:#}"));
    }
    Ok(text)
}

async fn dispatch(
    db: &Db,
    cfg: &Config,
    name: &str,
    args: &[String],
    out: &mut Vec<u8>,
) -> Result<()> {
    match name {
        "stats" => stats::flow(db, args, out).await,
        "modules" => modules_out(db, out).await,
        "papers" => paper::list_flow(db, args, out).await,
        "notes" => note::list_flow(db, args, false, out).await,
        "fav" => note::list_flow(db, args, true, out).await,
        "search" => search::flow(db, args, out).await,
        "whoami" => {
            login::whoami_flow(cfg, out)?;
            Ok(())
        }
        "dups" => dup::flow(db, args, out).await,
        "migrate" => {
            ensure(args == ["status"], "migrate 在 TUI 里只允许 `migrate status`")?;
            migrate::flow(db, args, out).await
        }
        "retag" => {
            ensure(args.is_empty(), "retag 在 TUI 里只允许预览（不带 apply）")?;
            retag::flow(db, args, out).await
        }
        "sync" => {
            ensure(
                args.first().map(String::as_str) == Some("status"),
                "sync 在 TUI 里只允许 `sync status`",
            )?;
            sync::flow(db, &cfg.device_id, args, out).await
        }
        other => match lookup(other) {
            Some(item) if !item.runnable => Err(anyhow::anyhow!(
                "`{}` 不是只读命令：{}",
                item.name,
                item.desc
            )),
            _ => Err(anyhow::anyhow!(
                "未知命令 `{other}`——输入 `help` 看行内模式的完整命令表"
            )),
        },
    }
}

fn ensure(condition: bool, message: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(anyhow::anyhow!("{message}"))
    }
}

/// `modules`：只有几行，直接在 TUI 里拼，不为了它去改 `main.rs` 的分发。
async fn modules_out(db: &Db, out: &mut Vec<u8>) -> Result<()> {
    let rows = db.module_counts().await?;
    let total: i64 = rows.iter().map(|row| row.total).sum();
    writeln!(out, "▎ 题库")?;
    writeln!(out, "  {} 模块 · {} 题", rows.len(), total)?;
    for row in &rows {
        writeln!(
            out,
            "  {} {}",
            ui::pad_display(&row.module, 16),
            ui::pad_display_right(&row.total.to_string(), 6)
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_has_no_duplicate_names() {
        let mut names: Vec<&str> = CATALOG.iter().map(|item| item.name).collect();
        names.sort_unstable();
        let mut deduped = names.clone();
        deduped.dedup();
        assert_eq!(names, deduped, "目录里命令名不能重复");
    }

    #[test]
    fn filter_matches_name_and_description() {
        let by_name = filter("stat");
        assert!(by_name.iter().any(|item| item.name == "stats"), "{by_name:?}");

        let by_desc = filter("错题");
        assert!(by_desc.iter().any(|item| item.name == "wrong"), "{by_desc:?}");

        assert_eq!(filter("").len(), CATALOG.len(), "空串列出全部");
        assert!(filter("不存在的命令").is_empty());
    }

    #[test]
    fn interactive_commands_are_not_runnable() {
        for name in ["practice", "review", "paper", "resume", "login"] {
            let item = lookup(name).unwrap_or_else(|| panic!("目录缺 {name}"));
            assert!(!item.runnable, "{name} 不该在 TUI 里直接执行");
        }
        for name in ["stats", "papers", "notes"] {
            assert!(lookup(name).expect("目录项").runnable, "{name} 应可执行");
        }
    }

    #[test]
    fn ensure_reports_the_reason() {
        assert!(ensure(true, "x").is_ok());
        let error = ensure(false, "只允许只读").expect_err("应报错");
        assert!(format!("{error:#}").contains("只允许只读"));
    }
}
