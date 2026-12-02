//! 表格屏：套卷 / 笔记 / 错题三类只读列表（S2b）。
//!
//! 接口契约固定在这里（外壳按此调用，改签名等于改协议）：[`Kind`] / [`TableAction`] /
//! [`Tables::load`] `|` [`handle_key`](Tables::handle_key) `|` [`draw`](Tables::draw) `|`
//! [`selected`](Tables::selected)。
//!
//! # 取数与渲染分开
//!
//! 数据在 [`Tables::load`] 一次取完（每类一到两次查询），之后的 [`Tables::draw`] 是
//! `&self` 的纯排版：不碰数据库、不 await、不改状态。所以外壳可以在任意一帧重复调用它，
//! 也不需要为了重绘而重新联网。
//!
//! # 列宽与截断
//!
//! 列宽只由 [`ColumnSpec`] 的 `Constraint` 决定，不手补空格；数字列 `Length` 右对齐，
//! 文本列 `Min`。文本按**显示宽度**截断（CJK 2 列），截断宽度不是拍脑袋的常数，而是用
//! 与 `Table` 同一组 `Constraint`、同一个列间距解出来的列宽——见 [`Tables::column_budgets`]，
//! 所以 80 列和 160 列下都正好卡在列边界上，不会把半行标题顶进下一列。
//!
//! # 视觉口径
//!
//! 照 `docs/research/mockup/01-home.png`：整屏页面底色 + 一块圆角面板（标题嵌在框顶）+
//! 表头（数字色、不加粗）+ 选中行整行聚焦色底与行首 `▌ ` + 底栏两行（键位提示 / 状态行）。
//! 颜色一律走 [`crate::tui::theme`]，本文件不出现任何 `Color::Rgb`。

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use chrono::{DateTime, Local, NaiveDate, Utc};
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Alignment, Constraint, Flex, Layout, Rect};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Cell, HighlightSpacing, Paragraph, Row, Table, TableState,
};
use ratatui::Frame;
use surrealdb::types::{Datetime, RecordId, SurrealValue};

use crate::db::{self, Db};
use crate::render::html_to_text;
use crate::ui;

use super::theme;

/// 表格屏的数据种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Papers,
    Notes,
    Wrong,
}

impl Kind {
    /// 面板标题（也用于输出面板/状态行的标题）。
    pub fn title(self) -> &'static str {
        match self {
            Kind::Papers => "套卷",
            Kind::Notes => "笔记与收藏",
            Kind::Wrong => "错题本",
        }
    }

    /// 列规格（表头 / 对齐 / 宽度约束）。渲染与截断都以它为唯一来源。
    fn specs(self) -> &'static [ColumnSpec] {
        match self {
            Kind::Papers => &PAPER_COLUMNS,
            Kind::Notes => &NOTE_COLUMNS,
            Kind::Wrong => &WRONG_COLUMNS,
        }
    }

    /// 空表时面板里那一行 muted 文案。
    fn empty_text(self) -> &'static str {
        match self {
            Kind::Papers => "还没有套卷，先运行 papers build 从题库生成",
            Kind::Notes => "还没有笔记或收藏，答题时 f 收藏、n <文本> 记笔记",
            Kind::Wrong => "错题本是空的",
        }
    }

    /// 标题栏右侧的排序说明（与行内 `papers` / `notes` / 错题本的口径一致）。
    fn order_hint(self) -> &'static str {
        match self {
            Kind::Papers => "按年份倒序",
            Kind::Notes => "按更新时间倒序",
            Kind::Wrong => "按错次倒序",
        }
    }
}

/// 表格屏上的一次按键结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableAction {
    /// 什么都不做（只更新了选中/滚动）。
    None,
    /// 退回首页。
    Close,
    /// 打开选中行（套卷=开卷；其余=看详情）。
    Open,
}

// ============================================================
// 列规格
// ============================================================

/// 一列的静态规格。
#[derive(Debug, Clone, Copy)]
struct ColumnSpec {
    /// 表头文字
    header: &'static str,
    /// 对齐方式：数字列右对齐，名称 / 摘要左对齐
    align: Alignment,
    /// 宽度约束：数字列 `Length`，文本列 `Min`（地区这类定长名称列用 `Max` 封顶）
    width: Constraint,
}

/// 套卷：序号 / 年份 / 地区 / 题量 / 建议分钟 / 标题。
///
/// 「地区」封顶 12 列：这一列的内容最长也就「内蒙古」三格，`Max` 让富余宽度全落给
/// 标题，否则 `Min` 会跟标题平分，把卷名挤窄。
const PAPER_COLUMNS: [ColumnSpec; 6] = [
    ColumnSpec {
        header: "序号",
        align: Alignment::Right,
        width: Constraint::Length(4),
    },
    ColumnSpec {
        header: "年份",
        align: Alignment::Right,
        width: Constraint::Length(6),
    },
    ColumnSpec {
        header: "地区",
        align: Alignment::Left,
        width: Constraint::Max(12),
    },
    ColumnSpec {
        header: "题量",
        align: Alignment::Right,
        width: Constraint::Length(6),
    },
    ColumnSpec {
        header: "建议分钟",
        align: Alignment::Right,
        width: Constraint::Length(10),
    },
    ColumnSpec {
        header: "标题",
        align: Alignment::Left,
        width: Constraint::Min(12),
    },
];

/// 笔记：模块 / 收藏标记 / 题干摘要 / 笔记摘要。
///
/// 「模块」封顶 16 列：题库里最长的模块名是「言语理解与表达」（14 列）。
const NOTE_COLUMNS: [ColumnSpec; 4] = [
    ColumnSpec {
        header: "模块",
        align: Alignment::Left,
        width: Constraint::Max(16),
    },
    ColumnSpec {
        header: "收藏",
        align: Alignment::Left,
        width: Constraint::Length(4),
    },
    ColumnSpec {
        header: "题干",
        align: Alignment::Left,
        width: Constraint::Min(16),
    },
    ColumnSpec {
        header: "笔记",
        align: Alignment::Left,
        width: Constraint::Min(12),
    },
];

/// 错题：模块 / 题干摘要 / 错次 / 下次到期。
const WRONG_COLUMNS: [ColumnSpec; 4] = [
    ColumnSpec {
        header: "模块",
        align: Alignment::Left,
        width: Constraint::Max(16),
    },
    ColumnSpec {
        header: "题干",
        align: Alignment::Left,
        width: Constraint::Min(16),
    },
    ColumnSpec {
        header: "错次",
        align: Alignment::Right,
        width: Constraint::Length(6),
    },
    ColumnSpec {
        header: "下次到期",
        align: Alignment::Left,
        width: Constraint::Length(12),
    },
];

/// 列间距：与首页表格同口径。
const COLUMN_SPACING: u16 = 2;
/// 行首高亮条 `▌ ` 的显示宽度（`Table` 会先从可用宽度里扣掉它）。
const HIGHLIGHT_WIDTH: u16 = 2;
/// 行首高亮条。
const HIGHLIGHT_SYMBOL: &str = "▌ ";
/// 笔记列表一次最多取多少条（表格屏是列表，不是全库导出）。
/// 翻页步长（一屏约 20 行，留一点叠行方便对照）。
const PAGE: isize = 15;

const NOTE_LIMIT: usize = 200;
/// 错题本一次最多取多少条（`db.wrongbook` 已按错次降序）。
const WRONG_LIMIT: usize = 200;
/// 题干 / 笔记进表格前的字符上限（真正的显示宽度截断在 [`Tables::draw`]）。
const CELL_PREVIEW_CHARS: usize = 120;

// ============================================================
// 表格屏状态
// ============================================================

/// 表格屏状态。数据在 [`Tables::load`] 里一次取完，渲染不再碰数据库。
pub struct Tables {
    kind: Kind,
    /// 每行每列的**原文**（数字已转成字符串，长文本未截断）。
    ///
    /// 不在这里截断：截断宽度取决于最后一刻的终端宽度，留给 [`Tables::draw`]。
    rows: Vec<Vec<String>>,
    /// 选中行（0 起）
    selected: usize,
}

impl Tables {
    /// 取数并构造表格屏；空结果也算成功（渲染空态）。
    pub async fn load(db: &Db, kind: Kind) -> anyhow::Result<Self> {
        let rows = match kind {
            Kind::Papers => paper_rows(db).await?,
            Kind::Notes => note_rows(db).await?,
            Kind::Wrong => wrong_rows(db).await?,
        };
        Ok(Self::new(kind, rows))
    }

    /// 用已经取好的行建立表格屏（`load` 与测试共用；选中行从第一行开始）。
    fn new(kind: Kind, rows: Vec<Vec<String>>) -> Self {
        Self {
            kind,
            rows,
            selected: 0,
        }
    }

    /// 当前选中的行号（0 起），空表为 `None`。
    pub fn selected(&self) -> Option<usize> {
        if self.rows.is_empty() {
            None
        } else {
            Some(self.selected)
        }
    }

    /// 这张表是哪一类。
    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// 表头（列名）。列名按类型固定，与 `draw` 里用的同一套文案。
    pub fn header(&self) -> Vec<&'static str> {
        match self.kind {
            Kind::Papers => vec!["序号", "年份", "地区", "题量", "建议分钟", "标题"],
            Kind::Notes => vec!["模块", "收藏", "题干", "笔记"],
            Kind::Wrong => vec!["模块", "题干", "错次", "下次到期"],
        }
    }

    /// 选中行的单元格。
    pub fn selected_row(&self) -> Option<&[String]> {
        self.rows.get(self.selected).map(Vec::as_slice)
    }

    /// 处理一次按键：`j/k`（含上下箭头）移动，`esc`/`q` 关闭。
    pub fn handle_key(&mut self, key: KeyEvent) -> TableAction {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => TableAction::Close,
            KeyCode::Enter => {
                if self.selected().is_some() {
                    TableAction::Open
                } else {
                    TableAction::None
                }
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.move_selection(1);
                TableAction::None
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.move_selection(-1);
                TableAction::None
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                self.move_selection(PAGE);
                TableAction::None
            }
            KeyCode::PageUp => {
                self.move_selection(-PAGE);
                TableAction::None
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.selected = 0;
                TableAction::None
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.selected = self.rows.len().saturating_sub(1);
                TableAction::None
            }
            _ => TableAction::None,
        }
    }

    /// 移动选中行（`delta` 为 ±1），到头即停；空表不动。
    fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let last = self.rows.len() - 1;
        self.selected = self.selected.saturating_add_signed(delta).min(last);
    }

    /// 是否因为「取前 N 条」而截断了列表（只看行数是否正好撞上上限）。
    fn truncated(&self) -> bool {
        match self.kind {
            Kind::Notes => self.rows.len() >= NOTE_LIMIT,
            Kind::Wrong => self.rows.len() >= WRONG_LIMIT,
            Kind::Papers => false,
        }
    }

    // ------------------------------------------------------------
    // 绘制
    // ------------------------------------------------------------

    /// 整屏绘制（含标题、表头、选中行、两行底栏）。
    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        // 整屏底色（设计稿 #15161c，不是终端默认黑）
        frame.render_widget(Block::default().style(theme::page_bg()), area);

        let [title_area, body_area, hint_area, status_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);

        self.draw_title(frame, title_area);
        self.draw_table(frame, body_area);
        draw_hint(frame, hint_area);
        self.draw_status(frame, status_area);
    }

    /// 标题栏：左「套卷」，右排序说明（条数与位置在状态行，不在这里重复）。
    fn draw_title(&self, frame: &mut Frame, area: Rect) {
        if area.width == 0 {
            return;
        }
        let left = Line::from(Span::styled(self.kind.title(), theme::title()));
        let right = Line::from(Span::styled(self.kind.order_hint(), theme::muted()))
            .alignment(Alignment::Right);
        frame.render_widget(Paragraph::new(left), area);
        frame.render_widget(Paragraph::new(right), area);
    }

    /// 面板 + 表头 + 数据行。空表也照画框线和表头，表头下面一行 muted 空态。
    fn draw_table(&self, frame: &mut Frame, area: Rect) {
        if area.width < 8 || area.height < 3 {
            return;
        }
        let block = self.panel();
        let inner = block.inner(area);
        if inner.width == 0 || inner.height == 0 {
            frame.render_widget(block, area);
            return;
        }

        // 截断宽度 = `Table` 自己解出来的列宽（同一个 solver、同一组 Constraint）。
        let budgets = self.column_budgets(inner.width);
        let specs = self.kind.specs();
        let header = Row::new(
            specs
                .iter()
                .map(|spec| aligned_cell(Span::raw(spec.header.to_string()), spec.align)),
        )
        .style(theme::header_row());

        let rows: Vec<Row<'static>> = self
            .rows
            .iter()
            .enumerate()
            .map(|(index, cells)| {
                let selected = index == self.selected;
                Row::new(
                    cells
                        .iter()
                        .zip(specs.iter())
                        .zip(budgets.iter())
                        .map(|((text, spec), budget)| {
                            let shown = elide(text, *budget);
                            if selected {
                                // 选中行不上任何前景色：整行由 row_highlight_style 覆盖成
                                // 深色字 + 聚焦色底（`Table` 会把高亮 patch 在单元格样式之上）。
                                aligned_cell(Span::raw(shown), spec.align)
                            } else {
                                styled_cell(shown, spec.align)
                            }
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .collect();

        let mut state = TableState::default();
        if !self.rows.is_empty() {
            state.select(Some(self.selected.min(self.rows.len() - 1)));
        }
        let widths: Vec<Constraint> = specs.iter().map(|spec| spec.width).collect();
        let table = Table::new(rows, widths)
            .header(header)
            .block(block)
            .column_spacing(COLUMN_SPACING)
            .row_highlight_style(theme::cursor_row())
            .highlight_symbol(Text::from(HIGHLIGHT_SYMBOL))
            .highlight_spacing(HighlightSpacing::Always);
        frame.render_stateful_widget(table, area, &mut state);

        if self.rows.is_empty() && inner.height >= 2 {
            // 表头占 inner 的第一行，空态落在它下面一行；
            // 横向让开行首高亮列（`▌ `），跟表头 / 数据行同一列起头。
            let empty_area = Rect {
                x: inner.x + HIGHLIGHT_WIDTH.min(inner.width),
                y: inner.y + 1,
                width: inner.width.saturating_sub(HIGHLIGHT_WIDTH),
                height: 1,
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    self.kind.empty_text(),
                    theme::muted(),
                ))),
                empty_area,
            );
        }
    }

    /// 表格屏只有一块面板，所以它永远是聚焦态。
    fn panel(&self) -> Block<'static> {
        let title = Line::from(vec![
            Span::styled(format!("{} ", self.kind.title()), theme::title()),
            Span::styled("[", theme::muted()),
            Span::styled(self.rows.len().to_string(), theme::number()),
            Span::styled("]", theme::muted()),
        ]);
        // 标题嵌在框线上，左右各留一格（与首页面板同口径）。
        let mut spans = vec![Span::raw(" ")];
        spans.extend(title.spans);
        spans.push(Span::raw(" "));
        Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::border_focus())
            .style(theme::panel_bg())
            .title(Line::from(spans))
    }

    /// 各列在给定内宽下的可用显示宽度。
    ///
    /// 复刻 `Table` 自己的求解方式：先从内宽里扣掉行首高亮列（`▌ ` 2 列），再用同一组
    /// `Constraint`、同一个 `column_spacing`、同样的 `Flex::Start` 切一次。这样截断宽度
    /// 正好等于 `Table` 实际给出的列宽，标题不会顶进「建议分钟」那一列。
    fn column_budgets(&self, inner_width: u16) -> Vec<usize> {
        let columns = inner_width.saturating_sub(HIGHLIGHT_WIDTH);
        let widths: Vec<Constraint> = self.kind.specs().iter().map(|spec| spec.width).collect();
        let rects = Layout::horizontal(widths)
            .flex(Flex::Start)
            .spacing(COLUMN_SPACING)
            .split(Rect::new(0, 0, columns, 1));
        rects.iter().map(|rect| usize::from(rect.width)).collect()
    }

    /// 状态行：左「共 N 条 · k/N」，右状态灯。
    fn draw_status(&self, frame: &mut Frame, area: Rect) {
        if area.width == 0 {
            return;
        }
        let [left_area, right_area] =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(10)]).areas(area);

        let left = if self.rows.is_empty() {
            Line::from(vec![
                Span::styled("共 ", theme::muted()),
                Span::styled("0", theme::number()),
                Span::styled(" 条", theme::muted()),
            ])
        } else {
            let mut spans = vec![
                Span::styled("共 ", theme::muted()),
                Span::styled(self.rows.len().to_string(), theme::number()),
                Span::styled(" 条 · ", theme::muted()),
                Span::styled((self.selected + 1).to_string(), theme::number()),
                Span::styled("/", theme::muted()),
                Span::styled(self.rows.len().to_string(), theme::number()),
            ];
            // 笔记 / 错题是「取前 N 条」，命中上限时要说明还有更多，别让数字骗人。
            if self.truncated() {
                spans.push(Span::styled("（仅前 ", theme::muted()));
                spans.push(Span::styled(self.rows.len().to_string(), theme::number()));
                spans.push(Span::styled(" 条）", theme::muted()));
            }
            Line::from(spans)
        };
        frame.render_widget(Paragraph::new(left), left_area);

        let lamp = Line::from(vec![
            Span::styled("●", theme::ok()),
            Span::raw(" "),
            Span::styled("在线", theme::muted()),
        ])
        .alignment(Alignment::Right);
        frame.render_widget(Paragraph::new(lamp), right_area);
    }
}

// ============================================================
// 底栏键位提示
// ============================================================

fn draw_hint(frame: &mut Frame, area: Rect) {
    if area.width == 0 {
        return;
    }
    // 只列**本屏真的能按**的键（与 `handle_key` 一一对应）。
    const HINTS: [(&str, &str); 3] = [("j/k", "移动"), ("esc", "返回"), ("q", "退出")];
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (index, (key, desc)) in HINTS.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" · ", theme::muted()));
        }
        spans.push(Span::styled(*key, theme::key()));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(*desc, theme::muted()));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

// ============================================================
// 三个数据分支
// ============================================================

/// 套卷：一次取全表（`fetch_papers` 的同一排序），序号就是 `paper <序号>` 的序号。
async fn paper_rows(db: &Db) -> Result<Vec<Vec<String>>> {
    let papers = crate::paper::paper_rows(db)
        .await
        .context("读取套卷列表失败")?;
    Ok(papers
        .into_iter()
        .map(|paper| {
            vec![
                paper.ordinal.to_string(),
                paper.year.to_string(),
                paper.region,
                paper.question_count.to_string(),
                paper.minutes.to_string(),
                paper.title,
            ]
        })
        .collect())
}

/// 笔记与收藏：`note::table_rows` 一次查完，行里已经带好模块与摘要。
async fn note_rows(db: &Db) -> Result<Vec<Vec<String>>> {
    let notes = crate::note::table_rows(db, NOTE_LIMIT)
        .await
        .context("读取笔记列表失败")?;
    Ok(notes
        .into_iter()
        .map(|note| {
            vec![
                note.module,
                if note.favorite { "★" } else { "" }.to_string(),
                note.stem,
                note.note,
            ]
        })
        .collect())
}

/// 错题本：`db.wrongbook` 给错次与到期，模块 / 题干靠一次批量查询补齐。
async fn wrong_rows(db: &Db) -> Result<Vec<Vec<String>>> {
    let entries = db
        .wrongbook(WRONG_LIMIT)
        .await
        .context("读取错题本失败")?;
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<RecordId> = entries
        .iter()
        .map(|entry| entry.question.clone())
        .collect();
    let briefs = question_briefs(db, &ids).await?;
    // 「今天」只算一次：200 行各自 `Local::now()` 会给出一排可能跨秒的日期。
    let today = Local::now().date_naive();
    Ok(entries
        .iter()
        .map(|entry| {
            let brief = briefs.get(&db::rid_key(&entry.question));
            vec![
                brief
                    .map(|brief| brief.module.clone())
                    .unwrap_or_else(|| MISSING_MODULE.to_string()),
                brief
                    .map(|brief| preview(&html_to_text(&brief.stem), CELL_PREVIEW_CHARS))
                    .unwrap_or_else(|| MISSING_STEM.to_string()),
                entry.wrong_count.to_string(),
                due_label(entry.due_at, today),
            ]
        })
        .collect())
}

/// 题目记录已丢失时的占位文案（`review_item` / `note` 可能比 `question` 活得久）。
const MISSING_MODULE: &str = "—";
const MISSING_STEM: &str = "（题目记录已丢失）";

/// 题干 / 模块的批量投影（只取列表要用的两列）。
///
/// `stats::fetch_modules_on` 做的是同一件事，但那是 `stats` 的私有实现、且只补模块；
/// 这里多要一列 `stem`，所以照它的形状另写一份，不去改 `stats.rs`。
#[derive(Debug, SurrealValue)]
struct QuestionBrief {
    id: RecordId,
    module: String,
    stem: String,
}

async fn question_briefs(db: &Db, ids: &[RecordId]) -> Result<BTreeMap<String, QuestionBrief>> {
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows: Vec<QuestionBrief> = db
        .client()
        .query("SELECT id, module, stem FROM question WHERE id IN $ids")
        .bind(("ids", ids.to_vec()))
        .await
        .context("读取错题模块失败")?
        .take(0)
        .context("解析错题摘要失败（id / module / stem 结构异常）")?;
    Ok(rows
        .into_iter()
        .map(|row| (db::rid_key(&row.id), row))
        .collect())
}

// ============================================================
// 文本小工具
// ============================================================

/// 按显示宽度截断，超长用 `…` 收尾。
///
/// `width` 为 0 时返回空串（终端太窄时宁可不画，也不要画出一个错的宽度）。
fn elide(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if ui::display_width(text) <= width {
        return text.to_string();
    }
    // 留 1 列给省略号本身。
    let budget = width - 1;
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let char_width = ui::display_width(&ch.to_string());
        if used + char_width > budget {
            break;
        }
        used += char_width;
        out.push(ch);
    }
    out.push('…');
    out
}

/// 单行预览：压掉换行、按字符截断（字符 ≠ 显示宽度，宽度截断在 [`elide`]）。
fn preview(text: &str, max_chars: usize) -> String {
    let one_line = text.replace(['\r', '\n'], " ");
    let trimmed = one_line.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let head: String = trimmed.chars().take(max_chars).collect();
    format!("{head}…")
}

/// 下次到期：按**本地日历**算，不按 24 小时折算。
///
/// 「今天 23:00 到期」在凌晨看应当还是「今天」，用 `num_days()` 的 24 小时桶会算成
/// 「逾期」，所以这里比较的是两个 `NaiveDate`。
fn due_label(due: Datetime, today: NaiveDate) -> String {
    let due: DateTime<Utc> = due.into();
    due_label_on(due.with_timezone(&Local).date_naive(), today)
}

fn due_label_on(due_date: NaiveDate, today: NaiveDate) -> String {
    match (due_date - today).num_days() {
        days if days < 0 => format!("逾期 {} 天", -days),
        0 => "今天".to_string(),
        1 => "明天".to_string(),
        days if days <= 6 => format!("{days} 天后"),
        _ => due_date.format("%m-%d").to_string(),
    }
}

/// 普通行的一格：数字列右对齐走数字色，文本列走正文色。
fn styled_cell(text: String, align: Alignment) -> Cell<'static> {
    let span = match align {
        Alignment::Right => Span::styled(text, theme::number()),
        _ => Span::styled(text, theme::body()),
    };
    aligned_cell(span, align)
}

/// 按列对齐渲染一格（`Table` 只按表格宽度裁剪，对齐得自己给到单元格）。
fn aligned_cell(span: Span<'static>, align: Alignment) -> Cell<'static> {
    Cell::from(Text::from(Line::from(span).alignment(align)))
}

#[cfg(test)]
mod tests {
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyModifiers;
    use ratatui::Terminal;

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// 翻页/首尾键：`g` 回第一行、`G` 到末行、空格与 PageDown 一次走 PAGE 行。
    #[test]
    fn paging_and_jump_keys_clamp_to_the_edges() {
        let mut table = papers();
        assert_eq!(table.selected(), Some(0), "初始选中第一行");
        let last = table.rows.len() - 1;

        assert_eq!(table.handle_key(key(KeyCode::Char('G'))), TableAction::None);
        assert_eq!(table.selected(), Some(last), "G 应到末行");
        assert_eq!(table.handle_key(key(KeyCode::Char('G'))), TableAction::None);
        assert_eq!(table.selected(), Some(last), "末行再按 G 不动");

        assert_eq!(table.handle_key(key(KeyCode::Char('g'))), TableAction::None);
        assert_eq!(table.selected(), Some(0), "g 应回首行");
        assert_eq!(table.handle_key(key(KeyCode::PageUp)), TableAction::None);
        assert_eq!(table.selected(), Some(0), "首行再 PageUp 不动");

        // 行数少于 PAGE，一次翻页直接到底。
        table.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(table.selected(), Some(last));
        assert_eq!(table.handle_key(key(KeyCode::Esc)), TableAction::Close);
    }

    /// 套卷样例：三行，列数与 [`PAPER_COLUMNS`] 对齐。
    fn papers() -> Tables {
        Tables::new(
            Kind::Papers,
            vec![
                vec![
                    "1".to_string(),
                    "2025".to_string(),
                    "山东".to_string(),
                    "90".to_string(),
                    "105".to_string(),
                    "2025 山东省公务员录用考试".to_string(),
                ],
                vec![
                    "2".to_string(),
                    "2024".to_string(),
                    "国考".to_string(),
                    "130".to_string(),
                    "120".to_string(),
                    "2024 国家公务员考试".to_string(),
                ],
                vec![
                    "3".to_string(),
                    "2023".to_string(),
                    "选调".to_string(),
                    "126".to_string(),
                    "116".to_string(),
                    "2023 选调生考试".to_string(),
                ],
            ],
        )
    }

    fn render(app: &Tables, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("测试终端");
        terminal
            .draw(|frame| app.draw(frame, frame.area()))
            .expect("表格屏应能渲染一帧");
        let buffer = terminal.backend().buffer();
        buffer
            .content()
            .chunks(width as usize)
            .map(row_text)
            .collect()
    }

    /// 一行 cell → 文本。
    ///
    /// `TestBackend` 里一个 CJK 字符占两格：第一格是字形，第二格被 reset 成空格。
    /// 直接拼 symbol 会得到「套 卷」这种带空格的串，所以宽字形的续格要跳过。
    fn row_text(cells: &[ratatui::buffer::Cell]) -> String {
        let mut text = String::new();
        let mut skip = false;
        for cell in cells {
            if skip {
                skip = false;
                continue;
            }
            let symbol = cell.symbol();
            text.push_str(symbol);
            if ui::display_width(symbol) >= 2 {
                skip = true;
            }
        }
        text
    }

    #[test]
    fn handle_key_moves_within_bounds() {
        let mut app = papers();
        assert_eq!(app.selected(), Some(0));

        // 到顶不再上移
        assert_eq!(
            app.handle_key(key(KeyCode::Char('k'))),
            TableAction::None,
            "移动不关闭界面"
        );
        assert_eq!(app.selected(), Some(0), "第一行再往上停在第一行");
        assert_eq!(app.handle_key(key(KeyCode::Up)), TableAction::None);
        assert_eq!(app.selected(), Some(0));

        // 到底不再下移
        for _ in 0..10 {
            app.handle_key(key(KeyCode::Char('j')));
        }
        assert_eq!(app.selected(), Some(2), "最后一行再往下停在最后一行");
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.selected(), Some(2));

        // 上下箭头与 j/k 同义
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.selected(), Some(1));
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.selected(), Some(2));
    }

    #[test]
    fn escape_and_q_close_the_screen() {
        let mut app = papers();
        assert_eq!(app.handle_key(key(KeyCode::Esc)), TableAction::Close);
        assert_eq!(app.handle_key(key(KeyCode::Char('q'))), TableAction::Close);
        // 其它键什么都不做；回车是「打开选中行」
        assert_eq!(app.handle_key(key(KeyCode::Char('r'))), TableAction::None);
        assert_eq!(app.handle_key(key(KeyCode::Enter)), TableAction::Open);
        // 空表回车不产生动作
        let mut empty = Tables::new(Kind::Notes, Vec::new());
        assert_eq!(empty.handle_key(key(KeyCode::Enter)), TableAction::None);
    }

    #[test]
    fn empty_table_has_no_selection_and_ignores_movement() {
        let mut app = Tables::new(Kind::Notes, Vec::new());
        assert_eq!(app.selected(), None);
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected(), None, "空表不该凭空出现选中行");
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.selected(), None);
    }

    #[test]
    fn renders_title_header_and_first_row() {
        let screen = render(&papers(), 100, 30).join("\n");
        assert!(screen.contains("套卷"), "缺标题栏：\n{screen}");
        for header in ["序号", "年份", "地区", "题量", "建议分钟", "标题"] {
            assert!(screen.contains(header), "缺表头「{header}」：\n{screen}");
        }
        assert!(
            screen.contains("2025 山东省公务员录用考试"),
            "缺第一行标题：\n{screen}"
        );
        assert!(screen.contains("山东"), "缺第一行地区：\n{screen}");
        assert!(screen.contains("105"), "缺第一行建议分钟：\n{screen}");
        assert!(screen.contains("j/k"), "缺底栏键位提示：\n{screen}");
        assert!(screen.contains("esc"), "底栏应写出 esc 返回：\n{screen}");
        assert!(screen.contains("在线"), "缺状态灯：\n{screen}");
        assert!(screen.contains("按年份倒序"), "标题栏缺排序说明：\n{screen}");
        assert!(screen.contains("共 3 条"), "状态行应报总条数：\n{screen}");
    }

    #[test]
    fn selected_row_is_filled_across_the_whole_width() {
        let app = papers();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("测试终端");
        terminal
            .draw(|frame| app.draw(frame, frame.area()))
            .expect("渲染");
        let buffer = terminal.backend().buffer();
        let focus = theme::palette().border_focus;
        let filled = buffer
            .content()
            .iter()
            .filter(|cell| cell.bg == focus)
            .count();
        assert!(filled >= 40, "选中行应整行铺聚焦色底，实际只有 {filled} 格");
        assert!(
            buffer.content().iter().any(|cell| cell.symbol() == "▌"),
            "选中行缺行首高亮条"
        );
    }

    #[test]
    fn notes_and_wrong_rows_render_their_own_headers() {
        let notes = Tables::new(
            Kind::Notes,
            vec![vec![
                "常识判断".to_string(),
                "★".to_string(),
                "下列不属于夫妻共同财产的是".to_string(),
                "租金属于婚后经营性收入".to_string(),
            ]],
        );
        let screen = render(&notes, 100, 30).join("\n");
        assert!(screen.contains("笔记与收藏"), "缺面板标题：\n{screen}");
        assert!(screen.contains("题干"), "缺表头「题干」：\n{screen}");
        assert!(screen.contains("下列不属于夫妻共同财产的是"), "{screen}");
        assert!(screen.contains("租金属于婚后经营性收入"), "{screen}");

        let wrong = Tables::new(
            Kind::Wrong,
            vec![vec![
                "常识判断".to_string(),
                "洲际导弹通常指射程大于 8000 公里的导弹".to_string(),
                "3".to_string(),
                "逾期 2 天".to_string(),
            ]],
        );
        let screen = render(&wrong, 100, 30).join("\n");
        assert!(screen.contains("错题本"), "缺面板标题：\n{screen}");
        assert!(screen.contains("错次"), "缺表头「错次」：\n{screen}");
        assert!(screen.contains("下次到期"), "缺表头「下次到期」：\n{screen}");
        assert!(screen.contains("逾期 2 天"), "缺到期列：\n{screen}");
    }

    #[test]
    fn empty_tables_render_the_frame_and_the_empty_state() {
        for kind in [Kind::Papers, Kind::Notes, Kind::Wrong] {
            let app = Tables::new(kind, Vec::new());
            let screen = render(&app, 100, 30).join("\n");
            assert!(
                screen.contains(kind.title()),
                "{kind:?} 缺标题栏：\n{screen}"
            );
            assert!(
                screen.contains(kind.empty_text()),
                "{kind:?} 缺空态文案：\n{screen}"
            );
            assert!(screen.contains("╭"), "{kind:?} 空表也要画框线：\n{screen}");
            assert!(screen.contains("共 0 条"), "{kind:?} 状态行：\n{screen}");
            // 极小终端只要不 panic 就算过（列宽会被压到 0）
            let _ = render(&app, 12, 5);
            let _ = render(&app, 4, 3);
        }
    }

    #[test]
    fn rows_render_at_80x24_without_panicking() {
        let screen = render(&papers(), 80, 24).join("\n");
        assert!(screen.contains("套卷"), "80×24 缺标题栏：\n{screen}");
        assert!(screen.contains("序号"), "80×24 缺表头：\n{screen}");
        assert!(screen.contains("山东"), "80×24 缺数据行：\n{screen}");
    }

    #[test]
    fn elide_never_exceeds_the_display_width_budget() {
        assert_eq!(elide("短标题", 10), "短标题", "放得下就原样返回");
        assert_eq!(elide("任意", 0), "", "宽度为 0 时不画");
        for width in 1..12 {
            let text = elide("一二三四五六七八九十", width);
            assert!(
                ui::display_width(&text) <= width,
                "width={width} 时得到 {text:?}（{} 列）",
                ui::display_width(&text)
            );
        }
        let cut = elide("2025 山东省公务员录用考试", 8);
        assert!(cut.ends_with('…'), "截断要有省略号：{cut:?}");
        assert!(ui::display_width(&cut) <= 8);
    }

    #[test]
    fn column_budgets_match_the_table_columns() {
        let app = papers();
        // 100 列终端：内宽 98，扣掉行首高亮 2 列与 5 个列间距后按约束切分。
        let budgets = app.column_budgets(98);
        assert_eq!(budgets.len(), PAPER_COLUMNS.len(), "每个约束都要有宽度");
        // 数字列是 Length，必须与约束一致。
        assert_eq!(budgets[0], 4, "序号列");
        assert_eq!(budgets[1], 6, "年份列");
        assert_eq!(budgets[3], 6, "题量列");
        assert_eq!(budgets[4], 10, "建议分钟列");
        // 标题列吃掉剩余宽度，且足够放下样例里最长的卷名。
        assert!(budgets[5] >= 20, "标题列应拿到剩余宽度，实际 {}", budgets[5]);
    }

    #[test]
    fn preview_collapses_newlines_and_truncates() {
        assert_eq!(preview("第一行\n第二行", 20), "第一行 第二行");
        assert_eq!(preview("  留白  ", 10), "留白");
        assert_eq!(preview("一二三四五", 3), "一二三…");
    }

    #[test]
    fn due_label_counts_local_calendar_days() {
        let today = NaiveDate::from_ymd_opt(2026, 3, 10).expect("日期");
        let day = |month, day| NaiveDate::from_ymd_opt(2026, month, day).expect("日期");
        assert_eq!(due_label_on(day(3, 8), today), "逾期 2 天");
        assert_eq!(due_label_on(day(3, 10), today), "今天");
        assert_eq!(due_label_on(day(3, 11), today), "明天");
        assert_eq!(due_label_on(day(3, 13), today), "3 天后");
        assert_eq!(due_label_on(day(3, 25), today), "03-25", "一周以外报日期");
    }

    // ---------------- 数据库薄层（内存库 + 真实 v2/v4 schema） ----------------

    /// 线上 v2 schema 原文（`mem_db` 用）
    const MIGRATION_V2: &str = include_str!("../../../../migrations/shuati/0002_m2_m3_m4.surql");
    /// 多用户：写入要带 owner，测试库也得有这张表结构
    const MIGRATION_V4: &str = include_str!("../../../../migrations/shuati/0004_auth.surql");

    async fn mem_db(db_name: &str) -> Db {
        let client = surrealdb::engine::any::connect("mem://")
            .await
            .expect("内存库可用");
        client
            .use_ns("shuati")
            .use_db(db_name)
            .await
            .expect("命名空间可用");
        shuati_core::db::migrate(&client)
            .await
            .expect("v1 基线应用失败");
        for (sql, what) in [(MIGRATION_V2, "v2"), (MIGRATION_V4, "v4")] {
            client
                .query(sql)
                .await
                .unwrap_or_else(|error| panic!("{what} schema 应用失败：{error}"))
                .check()
                .unwrap_or_else(|error| panic!("{what} schema 有错误：{error}"));
        }
        Db::from_client(client)
    }

    async fn seed_question(db: &Db, key: &str) -> RecordId {
        db.client()
            .query(
                "CREATE type::record('question', $key) CONTENT { \
                    module: '常识判断', qtype: 'single', \
                    stem: '<p>洲际导弹通常指射程大于 8000 公里的导弹。</p>', \
                    options: [{ key: 'A', text: '东风' }, { key: 'B', text: '长征' }], \
                    answer: ['A'], sources: [], weight: 1, tags: [], images: [], \
                    hash: $key, dup_candidates: [] }",
            )
            .bind(("key", key.to_string()))
            .await
            .expect("建题失败")
            .check()
            .expect("建题语句无错误");
        RecordId::new("question", key.to_string())
    }

    async fn seed_review(db: &Db, question: &RecordId, wrong: i64, due: DateTime<Utc>) {
        db.client()
            .query(
                "CREATE review_item CONTENT { question: $q, state: 'learning', ease: 2.5, \
                 interval_days: 1.0, repetitions: 1, lapses: 0, due_at: $due, \
                 last_reviewed_at: NONE, last_result: NONE, wrong_count: $wrong, \
                 device_id: 'test-device', created_at: time::now(), updated_at: time::now() }",
            )
            .bind(("q", question.clone()))
            .bind(("wrong", wrong))
            .bind(("due", Datetime::from(due)))
            .await
            .expect("写复习条目失败")
            .check()
            .expect("写复习条目语句无错误");
    }

    /// 错题表的取数路径整条真跑一遍 SQL：
    /// `db.wrongbook` → 一次批量补模块/题干 → 到期文案。
    #[tokio::test]
    async fn wrong_rows_join_modules_and_format_due_dates() {
        let db = mem_db("tables_wrong_test").await;
        let question = seed_question(&db, "qw").await;
        seed_review(&db, &question, 3, Utc::now() - chrono::Duration::days(2)).await;

        let rows = wrong_rows(&db).await.expect("错题取数");
        assert_eq!(rows.len(), 1, "一条错题应有一行");
        assert_eq!(rows[0][0], "常识判断", "模块来自批量补齐");
        assert!(
            rows[0][1].contains("洲际导弹"),
            "题干应压成纯文本：{:?}",
            rows[0][1]
        );
        assert_eq!(rows[0][2], "3", "错次来自 review_item");
        assert!(
            rows[0][3].starts_with("逾期"),
            "已过期的 due_at 应报逾期：{:?}",
            rows[0][3]
        );

        // 空错题本：不发 `IN $ids` 查询，直接空表
        let empty = mem_db("tables_wrong_empty_test").await;
        assert!(
            wrong_rows(&empty).await.expect("空错题本").is_empty(),
            "空库不该有行"
        );
    }
}
