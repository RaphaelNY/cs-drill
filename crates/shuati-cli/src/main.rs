use shuati_cli::config::Config;
use shuati_cli::db::{self, Db, QuestionFilter};
use shuati_cli::ui::{self, Tone};
use shuati_cli::{drill, dup, input as cli_input, login, migrate, note, paper, random, retag, review, search, stats, sync, tui};
use std::io::{BufRead, Write};

const HELP: &str = "\
命令：
  stats                 今日/累计统计（含到期复习数）
  practice [模块|all] [N] [--wrong|--new]
                        模块练习（默认 10 题；--wrong 只练错题，--new 只练没做过的）
  random [-i] [N]       全随机无限刷题（含图题默认跳过，-i 纳入；q 结束）
  wrong [模块|all] [N]  错题本（可按模块过滤，附分布条）
  wrong -r [模块]       直接把错题开练（默认 10 题）
  review [N]            到期复习，四档反馈调度（默认 20 题）
  search [-o] <关键词>  按题干/标签检索（-o 连选项一起扫，较慢）
  drill <关键词> [N]    把检索命中的题直接拿来练（默认 10 题）
  notes [N] / fav [N]   笔记与收藏列表（答题时 f 收藏、n 文本 记笔记）
  modules               列出模块与题量
  papers [关键词]       套卷列表（按卷名/地区匹配）
  papers review <卷>   回看某卷最近一次交卷的错题复盘
  papers build          从题库生成套卷（幂等，可重复执行）
  paper <序号|关键词>   开始套卷（计时；q 退出可续）
  resume [序号]         断点续刷（resume <序号> drop 放弃会话）
  sync [devices|status] 设备登记与跨设备增量报告
  dups [all|json <路径>] 题库疑似重复题的合并计划（只出计划，不执行）
  migrate [status]      schema 迁移（status 只读清单）
  retag [apply]         给题库回填「含图」标签（预览 / 执行）
  register              注册新用户（record access，口令存 argon2 哈希）
  login / logout        登录（把凭据存到 ~/.config/shuati/） / 清除本机凭据
  whoami                当前身份与凭据来源
  guide                 首次使用指引
  tui                   进全屏界面（无参数运行 shuati 也是它）
  help                  本帮助
  quit                  退出

全局参数：--plain 强制行内输出（等同 SHUATI_PLAIN=1），管道里永远走行内";

/// 取连接配置；没有凭据时先走一次登录/注册引导（首次使用就是这个场景）。
async fn load_config() -> anyhow::Result<Config> {
    match Config::from_env() {
        Ok(c) => Ok(c),
        Err(e) => {
            let stdout = std::io::stdout();
            let mut out = stdout.lock();
            writeln!(out, "{}", ui::paint(Tone::Warn, &format!("还没有配置连接凭据：{e}")))?;
            writeln!(
                out,
                "{}",
                ui::paint(
                    Tone::Dim,
                    "现在登录一次（回车用默认值）；输入 r 改成注册新用户。"
                )
            )?;
            let stdin = std::io::stdin();
            let mut input = stdin.lock();
            // 先读一行决定"登录"还是"注册"；空行 = 登录
            let mut first = String::new();
            let _ = input.read_line(&mut first)?;
            if matches!(first.trim(), "r" | "R" | "register" | "注册") {
                login::register_flow(
                    &mut input,
                    &mut out,
                    |url: &str,
                     ns: &str,
                     db: &str,
                     access: &str,
                     user: &str,
                     pass: &str|
                     -> anyhow::Result<()> {
                        tokio::task::block_in_place(|| {
                            tokio::runtime::Handle::current().block_on(db::signup(
                                url, ns, db, access, user, pass,
                            ))
                        })
                    },
                    true,
                )
                .await?;
            } else {
                login::login_flow(&mut input, &mut out, |cfg| async move {
                    login::verify(&cfg).await
                })
                .await?;
            }
            match Config::from_env() {
                Ok(c) => Ok(c),
                Err(_) => {
                    writeln!(out, "仍然没有可用凭据，退出。下次运行 `shuati login` 再试。")?;
                    std::process::exit(2);
                }
            }
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // `--plain` 只影响路由，不是命令：先从参数里摘掉，剩下的才是命令词
    let mut argv: Vec<String> = std::env::args().skip(1).collect();
    let plain = argv.iter().any(|a| a == "--plain") || std::env::var_os("SHUATI_PLAIN").is_some();
    argv.retain(|a| a != "--plain");

    let cfg = load_config().await?;

    // SHUATI_COLOR=always/never 覆盖自动探测（管道给 `less -R`、截图、日志都用得上）
    match std::env::var("SHUATI_COLOR").ok().as_deref() {
        Some("always") | Some("1") | Some("yes") => ui::set_color_override(Some(true)),
        Some("never") | Some("0") | Some("no") => ui::set_color_override(Some(false)),
        _ => {}
    }
    // 全屏路由：无参数 = 首页；`tui` = 显式进首页；`--plain` / SHUATI_PLAIN 强制行内
    let wants_tui = !plain && (argv.is_empty() || argv[0] == "tui");
    if wants_tui && tui::available() {
        let conn = db::connect(&cfg.url, &cfg.ns, &cfg.db, &cfg.user, &cfg.pass, cfg.auth, &cfg.access).await?;
        // 上次硬杀留下的 active 会话先收尾（与行内模式同一套规则）
        let _ = db::close_stale_sessions(&conn, &cfg.device_id, 30).await?;
        return tui::run(&conn, &cfg).await;
    }
    if wants_tui {
        println!("{}", ui::paint(Tone::Dim, "当前终端不支持全屏界面，改用行内模式（--plain 可显式指定）。"));
    }

    println!("{}", ui::paint(Tone::Dim, &format!("连接 {}/{} …", cfg.ns, cfg.db)));
    let conn = db::connect(&cfg.url, &cfg.ns, &cfg.db, &cfg.user, &cfg.pass, cfg.auth, &cfg.access).await?;

    println!(
        "{}",
        ui::rule_line("刷题 CLI", "help 看命令 · q 退出", ui::terminal_width())
    );
    println!(
        "{} {}",
        ui::paint(Tone::Title, "怎么用"),
        ui::paint(Tone::Dim, "答案输字母（多选连写 AC）· s 跳过 · f 收藏 · n 文本 记笔记 · q 退出")
    );
    println!("{HELP}");

    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    // 上次进程被硬杀（Ctrl-C 直接退、kill -9、断电）时留下的 active 会话，这里收尾。
    // 只碰本设备、非 paper、闲置 30 分钟以上的（paper 靠 cursor 续刷，不能收）。
    let stale = db::close_stale_sessions(&conn, &cfg.device_id, 30).await?;
    if !stale.is_empty() {
        writeln!(
            out,
            "注意：上次有 {} 个会话没正常结束，已按 attempt 记录回填计数并标记 abandoned：",
            stale.closed
        )?;
        for d in &stale.detail {
            writeln!(out, "  - {d}")?;
        }
    }

    // Ctrl-C 第一次 = 优雅收尾（读取端立刻给 EOF），第二次 = 强制退出
    cli_input::install_sigint_handler();
    let interrupted = cli_input::Flag::new();
    let mut input = std::io::BufReader::new(cli_input::spawn_stdin(interrupted.clone()));

    loop {
        if interrupted.is_set() {
            writeln!(
                out,
                "\n{}",
                ui::paint(Tone::Warn, "[中断] 当前会话已收尾，退出。")
            )?;
            break;
        }
        write!(out, "\n{} ", ui::paint(Tone::Accent, "shuati>"))?;
        out.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            break; // EOF（Ctrl-D / 管道关闭 / 收到中断）
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // 命令词 + 原样保留的余下参数（套卷标题/关键词含空格，不能按空白粗暴切分后只剩第一个词）
        let (cmd, rest) = match trimmed.find(char::is_whitespace) {
            Some(pos) => (&trimmed[..pos], trimmed[pos..].trim()),
            None => (trimmed, ""),
        };
        let tokens: Vec<String> = rest.split_whitespace().map(|s| s.to_string()).collect();
        match cmd {
            "quit" | "exit" | "q" => break,
            "help" | "h" | "?" => writeln!(out, "{HELP}")?,
            "tui" => {
                if tui::available() {
                    tui::run(&conn, &cfg).await?;
                } else {
                    writeln!(
                        out,
                        "{}",
                        ui::paint(Tone::Warn, "当前终端不支持全屏界面（或设了 SHUATI_PLAIN）。")
                    )?;
                }
            }
            "modules" => cmd_modules(&conn, &mut out).await?,
            "stats" => stats::flow(&conn, &tokens, &mut out).await?,
            "wrong" => match parse_wrong_args(&tokens) {
                // `wrong -r [模块]`：把错题（可按模块）直接开练
                Ok(args) if args.redo => {
                    let practice = PracticeArgs {
                        module: args.module,
                        n: args.limit.min(10),
                        filter: QuestionFilter::Wrong,
                    };
                    run_practice(&conn, &cfg, practice, &mut input, &mut out).await?
                }
                Ok(args) => {
                    cmd_wrong(
                        &conn,
                        args.module.as_deref(),
                        args.limit,
                        &mut out,
                    )
                    .await?
                }
                Err(msg) => writeln!(out, "{msg}")?,
            },
            "practice" => match parse_practice_args(&tokens) {
                Ok(args) => run_practice(&conn, &cfg, args, &mut input, &mut out).await?,
                Err(msg) => writeln!(out, "{msg}")?,
            },
            "drill" => match parse_drill_args(&tokens) {
                Ok((keyword, n)) => {
                    run_drill(&conn, &cfg, &keyword, n, &mut input, &mut out).await?
                }
                Err(msg) => writeln!(out, "{msg}")?,
            },
            "review" => {
                review::flow(&conn, &cfg.device_id, &tokens, &mut input, &mut out).await?
            }
            "papers" => {
                let mut parts = rest.splitn(2, char::is_whitespace);
                let sub = parts.next().unwrap_or("");
                let tail = parts.next().unwrap_or("").trim().to_string();
                match sub {
                    "build" => paper::generate_flow(&conn, &[], &mut out).await?,
                    // papers review <序号|关键词>：回看某卷最近一次交卷的错题
                    "review" => {
                        paper::review_flow(
                            &conn,
                            &cfg.device_id,
                            &[tail],
                            &mut input,
                            &mut out,
                        )
                        .await?
                    }
                    _ => paper::list_flow(&conn, &[rest.to_string()], &mut out).await?,
                }
            }
            "paper" => {
                paper::start_flow(
                    &conn,
                    &cfg.device_id,
                    &[rest.to_string()],
                    &mut input,
                    &mut out,
                )
                .await?
            }
            "resume" => {
                paper::resume_flow(&conn, &cfg.device_id, &tokens, &mut input, &mut out).await?
            }
            "sync" => sync::flow(&conn, &cfg.device_id, &tokens, &mut out).await?,
            "search" => search::flow(&conn, &tokens, &mut out).await?,
            "notes" => note::list_flow(&conn, &tokens, false, &mut out).await?,
            "fav" | "favorites" => note::list_flow(&conn, &tokens, true, &mut out).await?,
            "dups" => dup::flow(&conn, &tokens, &mut out).await?,
            "migrate" => migrate::flow(&conn, &tokens, &mut out).await?,
            "retag" => retag::flow(&conn, &tokens, &mut out).await?,
            "register" => {
                login::register_flow(
                    &mut input,
                    &mut out,
                    |url: &str,
                     ns: &str,
                     db: &str,
                     access: &str,
                     user: &str,
                     pass: &str|
                     -> anyhow::Result<()> {
                        // 这里在阻塞的 REPL 里：用当前 tokio 运行时驱动注册
                        tokio::task::block_in_place(|| {
                            tokio::runtime::Handle::current().block_on(db::signup(
                                url, ns, db, access, user, pass,
                            ))
                        })
                    },
                    true,
                )
                .await?
            }
            "whoami" => login::whoami_flow(&cfg, &mut out)?,
            "logout" => login::logout_flow(&mut out)?,
            "guide" => cmd_guide(&mut out)?,
            "random" | "endless" => {
                random::flow(&conn, &cfg.device_id, &tokens, &mut input, &mut out).await?
            }
            other => writeln!(out, "未知命令 {other:?}，输入 help 查看帮助")?,
        }
    }
    Ok(())
}

const GUIDE: &str = "\
第一次用，按这个顺序：

  1. 登录（一次就够）
       login          交互式填地址/账号/密码，验证通过后存到
                      ~/.config/shuati/credentials.env（600），以后直接开
       whoami         看当前连的是哪个库、用的哪个账号、凭据来自哪里

  2. 看看题库
       stats          题库规模、含图题数、今天的作答、复习与错题概览
       modules        各模块题量

  3. 开始刷题（四种模式）
       practice 常识判断 10        按模块练，权重随机
       practice all 20 --new      跨模块、只练没做过的
       practice all 20 --wrong    只练错题
       random                     全随机无限模式，q 结束
       paper 12                   套卷（先 papers 看列表；计时 + 交卷报告）
       review                     到期复习（SM-2 四档反馈）

  4. 回头复盘
       wrong                      错题本（带按模块分布）；wrong -r 直接重练
       papers review 12           某卷最近一次交卷的错题复盘
                                   输题号重练一题、输 all 重练整卷错题

  5. 找题与记录
       search 洲际导弹            题干/标签检索（-o 连选项一起扫）
       drill 洲际导弹 5           把检索结果直接开成练习
       答题时：f 收藏、n 文本 记笔记、s 跳过、q 退出
       notes / fav                回看收藏与笔记

  6. 其它
       sync                       多设备记账与体检（不做数据搬运）
       dups                       题库疑似重复题的合并计划（只读）
       migrate status             看 schema 迁移状态（migrate 应用）
       retag                      给题库回填「含图」标签

提示：
  · 颜色：NO_COLOR 关；SHUATI_COLOR=always|never 强制；tmux 下宽度自动跟随
  · 中断：Ctrl-C 一次优雅收尾、两次强制退出；意外退出下次启动会自动收尾
  · 详细说明见 docs/USAGE.md";

fn cmd_guide(out: &mut impl Write) -> anyhow::Result<()> {
    ui::rule(out, "使用指引", "docs/USAGE.md")?;
    writeln!(out, "{GUIDE}")?;
    Ok(())
}

async fn cmd_modules(conn: &Db, out: &mut impl Write) -> anyhow::Result<()> {
    let rows = conn.module_counts().await?;
    if rows.is_empty() {
        writeln!(out, "题库还是空的：先用 importer 导入题库。")?;
        return Ok(());
    }
    ui::section(out, "模块")?;
    let name_width = rows
        .iter()
        .map(|r| ui::display_width(&r.module))
        .max()
        .unwrap_or(0);
    let max = rows.iter().map(|r| r.total).max().unwrap_or(1).max(1);
    for r in &rows {
        let ratio = r.total as f64 / max as f64;
        writeln!(
            out,
            "  {} {}  {}",
            ui::pad_display(&r.module, name_width),
            ui::pad_display_right(&r.total.to_string(), 6),
            ui::paint(
                if ratio >= 0.5 { Tone::Accent } else { Tone::Dim },
                &ui::bar(ratio, 12)
            )
        )?;
    }
    writeln!(
        out,
        "{}",
        ui::paint(
            Tone::Dim,
            "\n提示：practice <模块> [题量] 开练；模块名支持 all 表示跨模块"
        )
    )?;
    Ok(())
}

/// `wrong [模块|all] [N] [-r]` 的解析结果
struct WrongArgs {
    module: Option<String>,
    limit: usize,
    redo: bool,
}

fn parse_wrong_args(tokens: &[String]) -> Result<WrongArgs, String> {
    let mut module: Option<String> = None;
    let mut limit: Option<usize> = None;
    let mut redo = false;
    for t in tokens {
        match t.as_str() {
            "-r" | "--redo" => {
                redo = true;
                continue;
            }
            other if other.starts_with('-') => {
                return Err(format!(
                    "未知开关 {other:?}\n用法：wrong [模块|all] [N] [-r]"
                ))
            }
            _ => {}
        }
        if let Ok(n) = t.parse::<usize>() {
            limit = Some(n.clamp(1, 200));
            continue;
        }
        if module.is_some() {
            return Err(format!(
                "用法：wrong [模块|all] [N] [-r]（多出来的 {t:?} 不认识）"
            ));
        }
        module = Some(t.clone());
    }
    let module = match module.as_deref() {
        None | Some("all") | Some("全部") => None,
        Some(_) => module,
    };
    Ok(WrongArgs {
        module,
        limit: limit.unwrap_or(20),
        redo,
    })
}

async fn cmd_wrong(
    conn: &Db,
    module: Option<&str>,
    limit: usize,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    // 题目模块在 question 上，`review_item` 只存引用：多取一些再按模块过滤，
    // 避免为了过滤去写跨表 GROUP BY（4.0.1 下不稳）。
    let fetch = if module.is_some() {
        limit.saturating_mul(10).min(200)
    } else {
        limit
    };
    let rows = conn.wrongbook(fetch).await?;
    if rows.is_empty() {
        writeln!(out, "错题本是空的，继续刷题吧。")?;
        return Ok(());
    }
    // 先把题目取出来（过滤与展示都靠它）
    let mut items: Vec<(shuati_core::model::Question, i64)> = Vec::new();
    for r in &rows {
        if let Some(q) = conn.question(&r.question).await? {
            if module.map(|m| q.module == m).unwrap_or(true) {
                items.push((q, r.wrong_count));
                if items.len() >= limit {
                    break;
                }
            }
        }
    }
    if items.is_empty() {
        writeln!(
            out,
            "模块 {module:?} 没有错题（输入 wrong 看全部，或 modules 查看模块名）。",
            module = module.unwrap_or("")
        )?;
        return Ok(());
    }
    writeln!(out)?;
    ui::rule(
        out,
        &format!("错题本{}", module.map(|m| format!(" · {m}")).unwrap_or_default()),
        &format!("{} 题 · 按累计答错次数", items.len()),
    )?;
    for (i, (q, wrong_count)) in items.iter().enumerate() {
        writeln!(
            out,
            "  {} {} {} {}",
            ui::paint(Tone::Accent, &format!("{:>2}.", i + 1)),
            ui::paint(Tone::Dim, &format!("[{}]", q.module)),
            ui::paint(Tone::Bad, &format!("✗{}", wrong_count)),
            ui::stem_preview(q, 40)
        )?;
    }
    // 按模块分布：错题多的时候一眼看出该先补哪块
    let mut counts: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    for (q, _) in &items {
        *counts.entry(q.module.clone()).or_insert(0) += 1;
    }
    if counts.len() > 1 {
        let mut by_module: Vec<(String, i64)> = counts.into_iter().collect();
        by_module.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let label_width = by_module
            .iter()
            .map(|(m, _)| ui::display_width(m))
            .max()
            .unwrap_or(0);
        writeln!(out, "  {}", ui::paint(Tone::Dim, "按模块："))?;
        ui::bar_list(out, &by_module, label_width, 12)?;
    }
    writeln!(
        out,
        "{}",
        ui::paint(
            Tone::Dim,
            "\n提示：wrong -r 直接把这些错题开练"
        )
    )?;
    Ok(())
}

/// `practice [模块|all] [N] [--wrong|--new]` 的解析结果
struct PracticeArgs {
    module: Option<String>,
    n: usize,
    filter: QuestionFilter,
}

fn parse_practice_args(tokens: &[String]) -> Result<PracticeArgs, String> {
    let mut module: Option<String> = None;
    let mut n: Option<usize> = None;
    let mut filter = QuestionFilter::All;
    for t in tokens {
        if let Some(f) = QuestionFilter::from_flag(t) {
            if filter != QuestionFilter::All {
                return Err("用法：practice [模块|all] [数量] [--wrong|--new]（过滤只能选一个）".into());
            }
            filter = f;
            continue;
        }
        if t.starts_with('-') {
            return Err(format!(
                "未知开关 {t:?}\n用法：practice [模块|all] [数量] [--wrong|--new]"
            ));
        }
        if let Ok(v) = t.parse::<usize>() {
            n = Some(v.clamp(1, 200));
            continue;
        }
        if module.is_some() {
            return Err(format!("用法：practice [模块|all] [数量] [--wrong|--new]（多出来的 {t:?} 不认识）"));
        }
        module = Some(t.clone());
    }
    let module = match module.as_deref() {
        None | Some("all") | Some("全部") => None,
        Some(_) => module,
    };
    Ok(PracticeArgs {
        module,
        n: n.unwrap_or(10),
        filter,
    })
}

fn scope_label(module: Option<&str>, filter: QuestionFilter) -> String {
    let m = module.unwrap_or("全部模块");
    match filter {
        QuestionFilter::All => m.to_string(),
        other => format!("{m} · 只练{}", other.label()),
    }
}

async fn run_practice(
    conn: &Db,
    cfg: &Config,
    args: PracticeArgs,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let questions = conn
        .pick_questions(args.module.as_deref(), args.n, args.filter, rand::random::<f64>)
        .await?;
    if questions.is_empty() {
        let scope = scope_label(args.module.as_deref(), args.filter);
        writeln!(
            out,
            "{scope}：没有符合条件的题目{}",
            match args.filter {
                QuestionFilter::Wrong => "（错题本还是空的：答错一题就会进来）",
                QuestionFilter::New => "（这个范围你都已经做过了，换 all 或去掉 --new）",
                QuestionFilter::All => "（输入 modules 查看可用模块）",
            }
        )?;
        return Ok(());
    }
    let title = format!("练习 · {}", scope_label(args.module.as_deref(), args.filter));
    writeln!(
        out,
        "\n{}",
        ui::rule_line(
            &format!("练习 · {}", scope_label(args.module.as_deref(), args.filter)),
            &format!("{} 题", questions.len()),
            ui::terminal_width()
        )
    )?;
    drill::run_questions(
        conn,
        &cfg.device_id,
        &title,
        args.module.as_deref(),
        "practice",
        &questions,
        input,
        out,
    )
    .await
}

/// `drill <关键词...> [N]`：把检索命中的题直接拿来练
fn parse_drill_args(tokens: &[String]) -> Result<(String, usize), String> {
    let mut words: Vec<String> = Vec::new();
    let mut n = 10usize;
    for (i, t) in tokens.iter().enumerate() {
        if t.starts_with('-') {
            return Err(format!("用法：drill <关键词> [数量]（未知开关 {t:?}）"));
        }
        if i + 1 == tokens.len() {
            if let Ok(v) = t.parse::<usize>() {
                n = v.clamp(1, 100);
                continue;
            }
        }
        words.push(t.clone());
    }
    let keyword = words.join(" ");
    let keyword = keyword.trim().to_string();
    if keyword.is_empty() {
        return Err("用法：drill <关键词> [数量]（先用 search 看看命中什么）".into());
    }
    Ok((keyword, n))
}

async fn run_drill(
    conn: &Db,
    cfg: &Config,
    keyword: &str,
    n: usize,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let args = search::SearchArgs {
        keyword: keyword.to_string(),
        limit: n,
        include_options: false,
    };
    let hits = search::search(conn, &args).await?;
    if hits.is_empty() {
        writeln!(out, "没有命中「{keyword}」的题；换个关键词，或先 search 看看。")?;
        return Ok(());
    }
    let questions: Vec<shuati_core::model::Question> =
        hits.into_iter().map(|h| h.question).collect();
    writeln!(
        out,
        "从检索结果开练：关键词「{keyword}」· {} 题（q 随时退出）",
        questions.len()
    )?;
    let title = format!("练题 · 关键词「{keyword}」");
    drill::run_questions(
        conn,
        &cfg.device_id,
        &title,
        None,
        "practice",
        &questions,
        input,
        out,
    )
    .await
}


#[cfg(test)]
mod tests {
    use super::*;

    fn toks(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn practice_args_read_module_count_and_filters() {
        let a = parse_practice_args(&toks(&["常识判断", "5"])).expect("标准用法");
        assert_eq!(a.module.as_deref(), Some("常识判断"));
        assert_eq!(a.n, 5);
        assert_eq!(a.filter, QuestionFilter::All);

        // 默认 10 题、模块可缺省（全部模块）
        let a = parse_practice_args(&[]).expect("空参");
        assert_eq!(a.module, None);
        assert_eq!(a.n, 10);

        // all / 全部 视作跨模块
        for m in ["all", "全部"] {
            let a = parse_practice_args(&toks(&[m, "--wrong"])).expect("跨模块错题");
            assert_eq!(a.module, None);
            assert_eq!(a.filter, QuestionFilter::Wrong);
        }

        // 开关顺序随意
        let a = parse_practice_args(&toks(&["--new", "数量关系", "20"])).expect("顺序随意");
        assert_eq!(a.module.as_deref(), Some("数量关系"));
        assert_eq!(a.n, 20);
        assert_eq!(a.filter, QuestionFilter::New);
    }

    #[test]
    fn practice_args_reject_bad_input() {
        // 两个过滤互斥
        assert!(parse_practice_args(&toks(&["--wrong", "--new"])).is_err());
        // 未知开关
        assert!(parse_practice_args(&toks(&["--image"])).is_err());
        // 两个模块名
        assert!(parse_practice_args(&toks(&["常识", "数量"])).is_err());
        // 题量钳制
        assert_eq!(
            parse_practice_args(&toks(&["常识", "9999"])).expect("钳制").n,
            200
        );
        assert_eq!(
            parse_practice_args(&toks(&["常识", "0"])).expect("钳制").n,
            1
        );
    }

    #[test]
    fn wrong_args_parse_module_limit_and_redo() {
        let a = parse_wrong_args(&[]).expect("默认");
        assert_eq!(a.module, None);
        assert_eq!(a.limit, 20);
        assert!(!a.redo);

        let a = parse_wrong_args(&toks(&["常识判断", "5"])).expect("模块+数量");
        assert_eq!(a.module.as_deref(), Some("常识判断"));
        assert_eq!(a.limit, 5);

        let a = parse_wrong_args(&toks(&["-r", "数量关系"])).expect("按模块重练");
        assert!(a.redo);
        assert_eq!(a.module.as_deref(), Some("数量关系"));

        // all / 全部 = 不限模块
        for m in ["all", "全部"] {
            assert_eq!(parse_wrong_args(&toks(&[m])).expect("跨模块").module, None);
        }

        assert!(parse_wrong_args(&toks(&["--oops"])).is_err(), "未知开关要报用法");
        assert!(parse_wrong_args(&toks(&["常识", "数量"])).is_err(), "两个模块名");
        assert_eq!(parse_wrong_args(&toks(&["常识", "9999"])).expect("钳制").limit, 200);
    }

    #[test]
    fn drill_args_split_keyword_and_count() {
        let (kw, n) = parse_drill_args(&toks(&["洲际导弹"])).expect("无题量");
        assert_eq!(kw, "洲际导弹");
        assert_eq!(n, 10);

        let (kw, n) = parse_drill_args(&toks(&["2023", "联考", "5"])).expect("带题量");
        assert_eq!(kw, "2023 联考");
        assert_eq!(n, 5);

        assert!(parse_drill_args(&[]).is_err(), "空关键词要报用法");
        assert!(parse_drill_args(&toks(&["-o", "x"])).is_err(), "未知开关");
    }

    #[test]
    fn scope_label_mentions_filter() {
        assert_eq!(scope_label(None, QuestionFilter::All), "全部模块");
        assert_eq!(
            scope_label(Some("常识判断"), QuestionFilter::Wrong),
            "常识判断 · 只练错题"
        );
    }
}
