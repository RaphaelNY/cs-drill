//! 全屏界面（`shuati` 无参数 / `shuati tui` 进入）。
//!
//! S2 起是一个薄外壳：首页（S1）+ 三种覆盖层——`:` 命令面板、命令输出面板、表格屏。
//! 首页数据与刷新仍走 [`crate::stats::home_data`]；命令执行统一交给 [`commands`]，
//! 外壳只负责按键路由与绘制。

use std::io::IsTerminal;
use std::time::Duration;

use anyhow::Context;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::config::Config;
use crate::db::{Db, QuestionFilter};
use crate::review::{self, Grade};
use crate::stats::home_data;

use drill::{Drill, DrillAction};
use home::{Home, Status};

pub mod answer;
pub mod commands;
pub mod drill;
pub mod home;
pub mod output;
pub mod paper;
pub mod palette;
pub mod random;
pub mod tables;
pub mod theme;

use output::{OutputAction, OutputPane};
use paper::{PaperAction, PaperDrill};
use random::{RandomAction, RandomDrill};
use palette::{Palette, PaletteAction};
use tables::{Kind, TableAction, Tables};

/// 当前环境能不能进全屏界面。
///
/// 全部满足才进：stdin/stdout 都是终端、`NO_COLOR` 未设、`TERM != dumb`、
/// `SHUATI_PLAIN` 未设（`--plain` 由 `main` 自己处理）。
pub fn available() -> bool {
    can_enter(
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
        env_flags(),
    )
}

/// 环境里的降级开关；读取集中在 [`env_flags`]，判定集中在 [`can_enter`]。
#[derive(Debug, Clone, Copy, Default)]
struct EnvFlags {
    no_color: bool,
    plain: bool,
    term_dumb: bool,
}

fn env_flags() -> EnvFlags {
    EnvFlags {
        no_color: std::env::var_os("NO_COLOR").is_some(),
        plain: std::env::var_os("SHUATI_PLAIN").is_some(),
        term_dumb: std::env::var("TERM")
            .map(|term| term.eq_ignore_ascii_case("dumb"))
            .unwrap_or(false),
    }
}

/// 纯判定：测试直接注入 tty 与降级标志，不碰进程环境。
fn can_enter(stdin_tty: bool, stdout_tty: bool, flags: EnvFlags) -> bool {
    stdin_tty && stdout_tty && !flags.no_color && !flags.plain && !flags.term_dumb
}

/// 备用屏幕 + 原始终端模式的守卫：正常返回、`?` 提前返回都能恢复终端
/// （panic 走 `ratatui::try_init` 装好的 hook）。
struct Screen(ratatui::DefaultTerminal);

impl Screen {
    fn enter() -> anyhow::Result<Self> {
        Ok(Self(ratatui::try_init().context("进入全屏界面失败")?))
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = ratatui::try_restore();
    }
}

/// 覆盖层：同一时刻最多一层。
enum Overlay {
    /// `:` 命令面板（浮在首页上）
    Palette(Palette),
    /// 命令输出（整屏）
    Output(OutputPane),
    /// 表格屏（整屏）
    Table(Tables),
    /// 答题屏（整屏）
    Drill(Box<Drill>),
    /// 套卷答题屏（整屏）
    Paper(Box<PaperDrill>),
    /// 无限模式（整屏）
    Random(Box<RandomDrill>),
}

/// 外壳状态。
struct App {
    home: Home,
    overlay: Option<Overlay>,
    /// 覆盖层是否需要重绘
    dirty: bool,
}

impl App {
    fn new(home: Home) -> Self {
        Self {
            home,
            overlay: None,
            dirty: true,
        }
    }

    fn mark(&mut self) {
        self.dirty = true;
        self.home.dirty = true;
    }
}

/// 按键处理结果。
enum Step {
    Continue,
    Quit,
}

/// 进全屏界面并跑主循环；退出时恢复终端。
pub async fn run(db: &Db, cfg: &Config) -> anyhow::Result<()> {
    // 先取数：失败时还没进备用屏幕，用户不会被困在空屏里。
    let data = home_data(db).await.context("读取首页数据失败")?;
    let mut app = App::new(Home::new(data));

    let mut screen = Screen::enter()?;
    let result = event_loop(&mut screen.0, db, cfg, &mut app).await;
    drop(screen);
    result
}

async fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    db: &Db,
    cfg: &Config,
    app: &mut App,
) -> anyhow::Result<()> {
    loop {
        if app.dirty || app.home.dirty {
            draw(terminal, app)?;
        }
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                if let Step::Quit = handle_key(terminal, app, db, cfg, key).await? {
                    return Ok(());
                }
            }
            Event::Resize(..) => app.mark(),
            _ => {}
        }
    }
}

/// 接一层按键要做的动作（先把覆盖层的可变借用结束，再动 `app`）。
enum Next {
    Idle,
    CloseOverlay,
    RunCommand(String),
    Submit,
    Advance,
    Skip,
    Favorite,
    Grade(Grade),
    Abandon,
    PaperSubmit,
    PaperAdvance,
    PaperSkip,
    PaperFavorite,
    PaperClose,
    RandomSubmit,
    RandomAdvance,
    RandomSkip,
    RandomFavorite,
    RandomQuit,
    TableOpen,
}

async fn handle_key(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    db: &Db,
    cfg: &Config,
    key: KeyEvent,
) -> anyhow::Result<Step> {
    // 全局：原始终端模式下 Ctrl-C 是普通按键，要自己处理。
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return Ok(Step::Quit);
    }

    if app.overlay.is_some() {
        let next = {
            let overlay = app.overlay.as_mut().expect("已判定 Some");
            match overlay {
                Overlay::Palette(palette) => match palette.handle_key(key) {
                    PaletteAction::None => Next::Idle,
                    PaletteAction::Close => Next::CloseOverlay,
                    PaletteAction::Run(line) => Next::RunCommand(line),
                },
                Overlay::Output(output) => match output.handle_key(key) {
                    OutputAction::None => Next::Idle,
                    OutputAction::Close => Next::CloseOverlay,
                },
                Overlay::Table(table) => match table.handle_key(key) {
                    TableAction::None => Next::Idle,
                    TableAction::Close => Next::CloseOverlay,
                    TableAction::Open => Next::TableOpen,
                },
                Overlay::Random(random) => match random.handle_key(key) {
                    RandomAction::None => Next::Idle,
                    RandomAction::Submit => Next::RandomSubmit,
                    RandomAction::Next => Next::RandomAdvance,
                    RandomAction::Skip => Next::RandomSkip,
                    RandomAction::Favorite => Next::RandomFavorite,
                    RandomAction::Quit => Next::RandomQuit,
                    RandomAction::Leave => Next::CloseOverlay,
                },
                Overlay::Paper(paper) => match paper.handle_key(key) {
                    PaperAction::None => Next::Idle,
                    PaperAction::Submit => Next::PaperSubmit,
                    PaperAction::Next => Next::PaperAdvance,
                    PaperAction::Skip => Next::PaperSkip,
                    PaperAction::Favorite => Next::PaperFavorite,
                    PaperAction::SaveAndQuit => Next::PaperClose,
                    PaperAction::Leave => Next::CloseOverlay,
                },
                Overlay::Drill(drill) => match drill.handle_key(key) {
                    DrillAction::None => Next::Idle,
                    DrillAction::Submit => Next::Submit,
                    DrillAction::Next => Next::Advance,
                    DrillAction::Skip => Next::Skip,
                    DrillAction::Favorite => Next::Favorite,
                    DrillAction::Grade(grade) => Next::Grade(grade),
                    DrillAction::Quit => Next::Abandon,
                    DrillAction::Leave => Next::CloseOverlay,
                },
            }
        };
        match next {
            Next::Idle => app.mark(),
            Next::CloseOverlay => {
                app.overlay = None;
                app.mark();
            }
            Next::RunCommand(line) => run_command(terminal, app, db, cfg, &line).await?,
            Next::Submit => {
                if let Some(Overlay::Drill(drill)) = app.overlay.as_mut() {
                    drill.submit(db, &cfg.device_id).await?;
                }
                app.mark();
            }
            Next::Advance => {
                if let Some(Overlay::Drill(drill)) = app.overlay.as_mut() {
                    drill.next(db).await?;
                }
                app.mark();
            }
            Next::Skip => {
                if let Some(Overlay::Drill(drill)) = app.overlay.as_mut() {
                    drill.skip(db).await?;
                }
                app.mark();
            }
            Next::Favorite => {
                if let Some(Overlay::Drill(drill)) = app.overlay.as_mut() {
                    drill.toggle_favorite(db, &cfg.device_id).await?;
                }
                app.mark();
            }
            Next::Grade(grade) => {
                if let Some(Overlay::Drill(drill)) = app.overlay.as_mut() {
                    drill.apply_grade(db, &cfg.device_id, grade).await?;
                }
                app.mark();
            }
            Next::TableOpen => {
                // 先把要用的行数据取成自有值，再动 overlay（借用先结束）。
                let opened = match app.overlay.as_ref() {
                    Some(Overlay::Table(table)) => table.selected_row().map(|row| {
                        (
                            table.kind(),
                            table
                                .header()
                                .iter()
                                .zip(row.iter())
                                .map(|(col, cell)| format!("{col}: {cell}"))
                                .collect::<Vec<_>>(),
                            row.first().cloned().unwrap_or_default(),
                        )
                    }),
                    _ => None,
                };
                if let Some((kind, lines, first)) = opened {
                    if kind == Kind::Papers {
                        app.overlay = None;
                        start_paper(terminal, app, db, cfg, PaperStart::New(first)).await?;
                    } else {
                        let title = format!("详情 · {}", kind.title());
                        let text = lines.join("\n");
                        app.overlay = Some(Overlay::Output(OutputPane::new(title, &text)));
                        app.mark();
                    }
                }
            }
            Next::RandomSubmit => {
                if let Some(Overlay::Random(random)) = app.overlay.as_mut() {
                    random.submit(db, &cfg.device_id).await?;
                }
                app.mark();
            }
            Next::RandomAdvance => {
                if let Some(Overlay::Random(random)) = app.overlay.as_mut() {
                    random.next(db).await?;
                }
                app.mark();
            }
            Next::RandomSkip => {
                if let Some(Overlay::Random(random)) = app.overlay.as_mut() {
                    random.skip(db).await?;
                }
                app.mark();
            }
            Next::RandomFavorite => {
                if let Some(Overlay::Random(random)) = app.overlay.as_mut() {
                    random.toggle_favorite(db, &cfg.device_id).await?;
                }
                app.mark();
            }
            Next::RandomQuit => {
                if let Some(Overlay::Random(random)) = app.overlay.as_mut() {
                    random.quit(db).await?;
                }
                app.mark();
            }
            Next::PaperSubmit => {
                if let Some(Overlay::Paper(paper)) = app.overlay.as_mut() {
                    paper.submit(db, &cfg.device_id).await?;
                }
                app.mark();
            }
            Next::PaperAdvance => {
                if let Some(Overlay::Paper(paper)) = app.overlay.as_mut() {
                    paper.next(db).await?;
                }
                app.mark();
            }
            Next::PaperSkip => {
                if let Some(Overlay::Paper(paper)) = app.overlay.as_mut() {
                    paper.skip(db).await?;
                }
                app.mark();
            }
            Next::PaperFavorite => {
                if let Some(Overlay::Paper(paper)) = app.overlay.as_mut() {
                    paper.toggle_favorite(db, &cfg.device_id).await?;
                }
                app.mark();
            }
            Next::PaperClose => {
                if let Some(Overlay::Paper(paper)) = app.overlay.as_mut() {
                    paper.save_and_quit(db).await?;
                }
                app.overlay = None;
                app.home.status = Status::Online;
                refresh(db, &mut app.home).await;
            }
            Next::Abandon => {
                if let Some(Overlay::Drill(drill)) = app.overlay.as_mut() {
                    drill.abandon(db).await?;
                }
                app.overlay = None;
                refresh(db, &mut app.home).await;
            }
        }
        return Ok(Step::Continue);
    }

    // 首页：帮助弹层优先吃掉按键（S1 已有行为）
    if app.home.show_help {
        match key.code {
            KeyCode::Esc | KeyCode::Char('?') => app.home.toggle_help(),
            KeyCode::Char('q') => return Ok(Step::Quit),
            _ => {}
        }
        app.mark();
        return Ok(Step::Continue);
    }

    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => return Ok(Step::Quit),
        KeyCode::Char('?') => app.home.toggle_help(),
        KeyCode::Char(':') => app.overlay = Some(Overlay::Palette(Palette::new())),
        KeyCode::Char('R') => start_random(terminal, app, db, cfg, &[]).await?,
        KeyCode::Char('p') => open_table(terminal, app, db, Kind::Papers).await?,
        KeyCode::Char('n') => open_table(terminal, app, db, Kind::Notes).await?,
        KeyCode::Char('w') => open_table(terminal, app, db, Kind::Wrong).await?,
        KeyCode::Enter => {
            let module = app
                .home
                .data
                .modules
                .get(app.home.selected)
                .map(|item| item.module.clone());
            start_practice(terminal, app, db, cfg, module, 10, QuestionFilter::All).await?;
        }
        KeyCode::Char('r') => {
            // 先把「刷新中」画出来，再 await 取数（await 不在 draw 里）。
            app.home.status = Status::Refreshing;
            app.mark();
            draw(terminal, app)?;
            refresh(db, &mut app.home).await;
        }
        KeyCode::Char('j') | KeyCode::Down => app.home.move_selection(1),
        KeyCode::Char('k') | KeyCode::Up => app.home.move_selection(-1),
        _ => {}
    }
    app.mark();
    Ok(Step::Continue)
}

/// 开一场练习：抽题 → 建会话 → 进答题屏。
///
/// 抽题失败或抽不到题只写状态行，不把用户关进空屏。
async fn start_practice(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    db: &Db,
    cfg: &Config,
    module: Option<String>,
    count: usize,
    filter: QuestionFilter,
) -> anyhow::Result<()> {
    app.home.status = Status::Refreshing;
    app.mark();
    draw(terminal, app)?;

    let questions = match db
        .pick_questions(module.as_deref(), count, filter, rand::random::<f64>)
        .await
    {
        Ok(questions) => questions,
        Err(error) => {
            app.home.apply_error(format!("{error:#}"));
            app.mark();
            draw(terminal, app)?;
            return Ok(());
        }
    };
    if questions.is_empty() {
        let scope = module.clone().unwrap_or_else(|| "全部".to_string());
        app.home
            .apply_error(format!("没有可练的题（{scope}）"));
        app.mark();
        draw(terminal, app)?;
        return Ok(());
    }

    let title = match &module {
        Some(name) => format!("练习 · {name}"),
        None => "练习 · 全部".to_string(),
    };
    match Drill::start(
        db,
        &cfg.device_id,
        &title,
        module.as_deref(),
        "practice",
        questions,
    )
    .await
    {
        Ok(Some(drill)) => {
            app.home.status = Status::Online;
            app.overlay = Some(Overlay::Drill(Box::new(drill)));
        }
        Ok(None) => app
            .home
            .apply_error("抽到的题没有记录 id，无法落库".to_string()),
        Err(error) => app.home.apply_error(format!("{error:#}")),
    }
    app.mark();
    draw(terminal, app)?;
    Ok(())
}

/// 开一场复习：取到期队列 → 建 review 会话 → 进答题屏（四档反馈）。
async fn start_review(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    db: &Db,
    cfg: &Config,
    limit: usize,
) -> anyhow::Result<()> {
    app.home.status = Status::Refreshing;
    app.mark();
    draw(terminal, app)?;

    let questions = match review::queue(db, limit).await {
        Ok(questions) => questions,
        Err(error) => {
            app.home.apply_error(format!("{error:#}"));
            app.mark();
            draw(terminal, app)?;
            return Ok(());
        }
    };
    if questions.is_empty() {
        app.home
            .apply_error("没有到期的复习题：答错过的题会按 SM-2 间隔回来".to_string());
        app.mark();
        draw(terminal, app)?;
        return Ok(());
    }
    match Drill::start_review(db, &cfg.device_id, questions).await {
        Ok(Some(drill)) => {
            app.home.status = Status::Online;
            app.overlay = Some(Overlay::Drill(Box::new(drill)));
        }
        Ok(None) => app.home.apply_error("到期的题都没有记录 id".to_string()),
        Err(error) => app.home.apply_error(format!("{error:#}")),
    }
    app.mark();
    draw(terminal, app)?;
    Ok(())
}

/// 开无限模式：取候选池 → 建会话 → 进答题屏。
async fn start_random(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    db: &Db,
    cfg: &Config,
    args: &[String],
) -> anyhow::Result<()> {
    app.home.status = Status::Refreshing;
    app.mark();
    draw(terminal, app)?;
    match RandomDrill::start(db, &cfg.device_id, args).await {
        Ok(Some(drill)) => {
            app.home.status = Status::Online;
            app.overlay = Some(Overlay::Random(Box::new(drill)));
        }
        Ok(None) => app.home.apply_error(
            "这个范围里没有可抽的题（--wrong 需要错题本非空；含图题加 -i）".to_string(),
        ),
        Err(error) => app.home.apply_error(format!("{error:#}")),
    }
    app.mark();
    draw(terminal, app)?;
    Ok(())
}

/// 开卷 / 续卷的两种入口。
enum PaperStart {
    /// 按序号或关键词开新卷
    New(String),
    /// 续最近一条 active 套卷
    Resume,
}

/// 开卷或续卷：进套卷答题屏。`q` 在屏内是「保存并退出」，会话保持 active。
async fn start_paper(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    db: &Db,
    cfg: &Config,
    start: PaperStart,
) -> anyhow::Result<()> {
    app.home.status = Status::Refreshing;
    app.mark();
    draw(terminal, app)?;

    let drill = match start {
        PaperStart::New(selector) => PaperDrill::start(db, &cfg.device_id, &selector).await,
        PaperStart::Resume => PaperDrill::resume(db).await,
    };
    match drill {
        Ok(Some(drill)) => {
            app.home.status = Status::Online;
            app.overlay = Some(Overlay::Paper(Box::new(drill)));
        }
        Ok(None) => app
            .home
            .apply_error("没有可续的套卷会话（用 p 打开列表，或 `paper <序号>` 开新卷）".to_string()),
        Err(error) => app.home.apply_error(format!("{error:#}")),
    }
    app.mark();
    draw(terminal, app)?;
    Ok(())
}

/// 跑一条命令：先把「执行中」画出来，再把结果装进输出面板。
async fn run_command(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    db: &Db,
    cfg: &Config,
    line: &str,
) -> anyhow::Result<()> {
    // `random [-i] [--wrong|--new]`：无限模式。
    if line.split_whitespace().next() == Some("random") {
        let args: Vec<String> = line
            .split_whitespace()
            .skip(1)
            .map(str::to_string)
            .collect();
        app.overlay = None;
        start_random(terminal, app, db, cfg, &args).await?;
        return Ok(());
    }

    // `paper <序号|关键词>`：开卷，进套卷答题屏。
    if line.split_whitespace().next() == Some("paper") {
        let selector = line.trim_start_matches("paper").trim().to_string();
        if selector.is_empty() {
            app.overlay = Some(Overlay::Output(OutputPane::new(
                "命令 · paper",
                "用法：paper <序号|关键词>（用 p 打开套卷列表查序号）",
            )));
            app.mark();
            draw(terminal, app)?;
            return Ok(());
        }
        app.overlay = None;
        start_paper(terminal, app, db, cfg, PaperStart::New(selector)).await?;
        return Ok(());
    }

    // `resume`：续最近一条 active 套卷。
    if line.trim() == "resume" {
        app.overlay = None;
        start_paper(terminal, app, db, cfg, PaperStart::Resume).await?;
        return Ok(());
    }

    // `review [N]`：取到期队列，进复习屏（四档反馈）。
    if line.split_whitespace().next() == Some("review") {
        let limit = line
            .split_whitespace()
            .nth(1)
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(20)
            .max(1);
        app.overlay = None;
        start_review(terminal, app, db, cfg, limit).await?;
        return Ok(());
    }

    // `practice …` 不是只读命令：它要进答题屏，而不是把输出贴到面板里。
    if line.split_whitespace().next() == Some("practice") {
        let args: Vec<String> = line
            .split_whitespace()
            .skip(1)
            .map(str::to_string)
            .collect();
        match drill::parse_practice_args(&args) {
            Ok((module, count, filter)) => {
                app.overlay = None;
                start_practice(terminal, app, db, cfg, module, count, filter).await?;
            }
            Err(error) => {
                app.overlay = Some(Overlay::Output(OutputPane::new(
                    format!("命令 · {line}"),
                    &format!("参数有误：{error:#}"),
                )));
                app.mark();
                draw(terminal, app)?;
            }
        }
        return Ok(());
    }

    let title = format!("命令 · {line}");
    app.overlay = Some(Overlay::Output(OutputPane::new(
        title.clone(),
        "正在执行…",
    )));
    app.mark();
    draw(terminal, app)?;

    let text = match commands::run_line(db, cfg, line).await {
        Ok(text) => text,
        Err(error) => format!("命令失败：{error:#}"),
    };
    app.overlay = Some(Overlay::Output(OutputPane::new(title, &text)));
    app.mark();
    draw(terminal, app)?;
    Ok(())
}

/// 打开表格屏：取数失败只写状态行，不把用户关进空屏。
async fn open_table(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    db: &Db,
    kind: Kind,
) -> anyhow::Result<()> {
    app.home.status = Status::Refreshing;
    app.mark();
    draw(terminal, app)?;
    match Tables::load(db, kind).await {
        Ok(table) => {
            app.home.status = Status::Online;
            app.overlay = Some(Overlay::Table(table));
        }
        Err(error) => app.home.apply_error(format!("{error:#}")),
    }
    app.mark();
    Ok(())
}

fn draw(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> anyhow::Result<()> {
    terminal.draw(|frame| match &app.overlay {
        Some(Overlay::Palette(palette)) => {
            home::draw(frame, &app.home);
            palette.draw(frame, frame.area());
        }
        Some(Overlay::Output(output)) => output.draw(frame, frame.area()),
        Some(Overlay::Table(table)) => table.draw(frame, frame.area()),
        Some(Overlay::Drill(drill)) => drill.draw(frame, frame.area()),
        Some(Overlay::Paper(paper)) => paper.draw(frame, frame.area()),
        Some(Overlay::Random(random)) => random.draw(frame, frame.area()),
        None => home::draw(frame, &app.home),
    })?;
    app.dirty = false;
    app.home.dirty = false;
    Ok(())
}

/// 重新取数：成功换数据，失败把错误写到状态行且不退出。
async fn refresh(db: &Db, app: &mut Home) {
    match home_data(db).await {
        Ok(data) => app.apply_refresh(data),
        Err(error) => app.apply_error(format!("{error:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags() -> EnvFlags {
        EnvFlags::default()
    }

    #[test]
    fn can_enter_needs_both_ends_to_be_a_terminal() {
        assert!(can_enter(true, true, flags()));
        assert!(!can_enter(true, false, flags()), "stdout 不是终端时不能进");
        assert!(!can_enter(false, true, flags()), "stdin 不是终端时不能进");
    }

    #[test]
    fn shuati_plain_forces_the_inline_mode() {
        // 薄壳把 SHUATI_PLAIN=1 读成 EnvFlags::plain，判定层只认这个标志。
        assert!(!can_enter(true, true, EnvFlags { plain: true, ..flags() }));
    }

    #[test]
    fn no_color_and_dumb_term_force_the_inline_mode() {
        assert!(!can_enter(true, true, EnvFlags { no_color: true, ..flags() }));
        assert!(!can_enter(true, true, EnvFlags { term_dumb: true, ..flags() }));
    }
}
