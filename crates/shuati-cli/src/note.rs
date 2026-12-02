//! 收藏与笔记：一题一条 `note` 记录，确定性 id（`note:⟨db::rid_key(question)⟩`）。
//!
//! # 为什么不物理删除
//! 设计口径（见 `docs/plan/2026-11-27-shuati-m2-m4-schema.md` §4）：取消收藏 = `favorite=false`，
//! 清空笔记 = `content=''`，记录保留。这样多设备同步不会出现"一端删了、另一端又建回来"的
//! 拉锯，`note.question` 的唯一索引也不会被撞。
//!
//! # 答题期的元命令
//! 练习 / 复习 / 套卷三条流程在**读答案那一行**先过 [`handle_answer_meta`]：
//! `f` 收藏、`n 文本` 记笔记（`n` 单独输入 = 清空）、`笔记 文本` 同义。
//! 返回 `true` 表示这一行被消费掉了，调用方应重新提示同一题。

use crate::db::{self, Db};
use crate::ui;
use anyhow::Result;
use std::collections::BTreeMap;
use std::io::Write;
use surrealdb::engine::any::Any;
use surrealdb::types::{Datetime, RecordId, SurrealValue};
use surrealdb::Surreal;

/// 答题输入行里的"元命令"
#[derive(Debug, Clone, PartialEq)]
pub enum MetaCommand {
    /// 切换收藏状态
    Favorite,
    /// 写笔记；空串表示清空
    Note(String),
    /// 不是元命令，交给正常的答案解析
    Ignore,
}

/// 解析元命令。大小写不敏感；`f` / `fav` / `收藏`、`n` / `note` / `笔记`。
pub fn parse_meta(line: &str) -> MetaCommand {
    let t = line.trim();
    if t.is_empty() {
        return MetaCommand::Ignore;
    }
    let lower = t.to_lowercase();
    if matches!(lower.as_str(), "f" | "fav" | "favorite" | "收藏") {
        return MetaCommand::Favorite;
    }
    // 前缀写法：`n 文本` / `note 文本` / `笔记 文本`（按原串切片，保留正文原始大小写）
    for kw in ["note ", "n ", "笔记 "] {
        if lower.starts_with(kw) {
            return MetaCommand::Note(t[kw.len()..].trim().to_string());
        }
    }
    if matches!(lower.as_str(), "n" | "note" | "笔记") {
        return MetaCommand::Note(String::new());
    }
    MetaCommand::Ignore
}

/// `note` 表的一行
#[derive(Debug, Clone, SurrealValue)]
pub struct NoteRow {
    pub question: RecordId,
    pub favorite: bool,
    pub content: String,
    pub updated_at: Datetime,
}

/// 只取收藏位（切换时用）
#[derive(Debug, SurrealValue)]
struct FavoriteProbe {
    favorite: bool,
}

/// note 记录的确定性 key：直接复用 question 的 rid_key
fn note_key(question: &RecordId) -> String {
    db::rid_key(question)
}

// ---------------------------------------------------------------------------
// 公开层：只做 `Db → client` 转发，流程代码只用这一层
// ---------------------------------------------------------------------------

/// 切换收藏，返回切换后的状态
pub async fn toggle_favorite(db: &Db, question: &RecordId, device_id: &str) -> Result<bool> {
    toggle_favorite_on(db.client(), question, device_id).await
}

/// 写笔记；`text` 为空即清空（记录保留）
pub async fn set_note(db: &Db, question: &RecordId, device_id: &str, text: &str) -> Result<()> {
    set_note_on(db.client(), question, device_id, text).await
}

/// 读一条 note（不存在返回 None）
pub async fn get(db: &Db, question: &RecordId) -> Result<Option<NoteRow>> {
    get_on(db.client(), question).await
}

/// 列出"有收藏或有笔记"的记录；`only_fav` 只看收藏
pub async fn list(db: &Db, only_fav: bool, limit: usize) -> Result<Vec<NoteRow>> {
    list_on(db.client(), only_fav, limit).await
}

/// `notes [N]` / `fav [N]` 的列表流程
pub async fn list_flow(
    db: &Db,
    args: &[String],
    only_fav: bool,
    out: &mut impl Write,
) -> Result<()> {
    list_flow_on(db.client(), args, only_fav, out).await
}

/// 答题期元命令拦截。返回 `true` 表示这一行已被消费（调用方重新提示同一题）。
pub async fn handle_answer_meta(
    db: &Db,
    device_id: &str,
    question: &RecordId,
    line: &str,
    out: &mut impl Write,
) -> Result<bool> {
    handle_answer_meta_on(db.client(), device_id, question, line, out).await
}

// ---------------------------------------------------------------------------
// 实现层：统一接 `Surreal<Any>`，测试用内存库直接驱动同一段代码
// ---------------------------------------------------------------------------

async fn toggle_favorite_on(
    client: &Surreal<Any>,
    question: &RecordId,
    device_id: &str,
) -> Result<bool> {
    let current: Vec<FavoriteProbe> = client
        .query("SELECT favorite FROM note WHERE question = $q LIMIT 1")
        .bind(("q", question.clone()))
        .await?
        .take(0)?;
    let next = !current.first().map(|row| row.favorite).unwrap_or(false);
    client
        .query(
            "UPSERT type::record('note', string::concat(type::string($auth.id ?? 'root'), ':', $key)) SET \
                question = $q, favorite = $fav, content = content ?? '', owner = $auth.id, \
                device_id = $d, created_at = created_at ?? time::now(), updated_at = time::now()",
        )
        .bind(("key", note_key(question)))
        .bind(("q", question.clone()))
        .bind(("fav", next))
        .bind(("d", device_id.to_string()))
        .await?
        .check()?;
    Ok(next)
}

async fn set_note_on(
    client: &Surreal<Any>,
    question: &RecordId,
    device_id: &str,
    text: &str,
) -> Result<()> {
    client
        .query(
            "UPSERT type::record('note', string::concat(type::string($auth.id ?? 'root'), ':', $key)) SET \
                question = $q, favorite = favorite ?? false, content = $c, owner = $auth.id, \
                device_id = $d, created_at = created_at ?? time::now(), updated_at = time::now()",
        )
        .bind(("key", note_key(question)))
        .bind(("q", question.clone()))
        .bind(("c", text.to_string()))
        .bind(("d", device_id.to_string()))
        .await?
        .check()?;
    Ok(())
}

async fn get_on(client: &Surreal<Any>, question: &RecordId) -> Result<Option<NoteRow>> {
    let rows: Vec<NoteRow> = client
        .query(
            "SELECT question, favorite, content, updated_at FROM note \
             WHERE question = $q LIMIT 1",
        )
        .bind(("q", question.clone()))
        .await?
        .take(0)?;
    Ok(rows.into_iter().next())
}

async fn list_on(client: &Surreal<Any>, only_fav: bool, limit: usize) -> Result<Vec<NoteRow>> {
    let sql = if only_fav {
        "SELECT question, favorite, content, updated_at FROM note \
         WHERE favorite = true ORDER BY updated_at DESC LIMIT $l"
    } else {
        "SELECT question, favorite, content, updated_at FROM note \
         WHERE favorite = true OR content != '' ORDER BY updated_at DESC LIMIT $l"
    };
    let rows: Vec<NoteRow> = client
        .query(sql)
        .bind(("l", i64::try_from(limit).unwrap_or(i64::MAX)))
        .await?
        .take(0)?;
    Ok(rows)
}

// ---------------------------------------------------------------------------
// 表格屏（全屏 TUI）用的投影
// ---------------------------------------------------------------------------

/// 列表里的一行：笔记记录 + 一次批量补齐的模块与题干摘要。
///
/// 题干在这里走 `html_to_text` + 压成单行 + 按字符截断（[`preview`]）：数据层只保证
/// "不是一坨 HTML、不会无限长"，真正的按显示宽度截断归渲染层（`tui::tables`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteTableRow {
    /// 所属模块；题目记录已丢失时是 `MISSING_MODULE`
    pub module: String,
    /// 是否收藏
    pub favorite: bool,
    /// 题干单行摘要；题目记录已丢失时是 `MISSING_STEM`
    pub stem: String,
    /// 笔记单行摘要（没有笔记时是空串）
    pub note: String,
}

/// 题目记录已丢失时的占位文案（`note` 记录比 `question` 活得久）。
const MISSING_MODULE: &str = "—";
const MISSING_STEM: &str = "（题目记录已丢失）";
/// 数据层给渲染层留的最大字符数：够宽也不至于让一屏 200 行把整段题面搬进内存。
const TABLE_PREVIEW_CHARS: usize = 120;

/// 笔记与收藏列表（表格屏取数）：[`list_on`] 同一条查询，再补一次模块 / 题干。
///
/// 与 `list_flow_on` 的区别只在**怎么补模块**：那边逐行 `question_on`（N 次往返），
/// 这里一次 `SELECT id, module, stem FROM question WHERE id IN $ids` 拿全，
/// 因为表格屏一屏就是几十上百行。
pub async fn table_rows(db: &Db, limit: usize) -> Result<Vec<NoteTableRow>> {
    let notes = list_on(db.client(), false, limit).await?;
    if notes.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<RecordId> = notes.iter().map(|row| row.question.clone()).collect();
    let briefs = question_briefs_on(db.client(), &ids).await?;
    Ok(notes
        .into_iter()
        .map(|row| {
            let brief = briefs.get(&db::rid_key(&row.question));
            NoteTableRow {
                module: brief
                    .map(|brief| brief.module.clone())
                    .unwrap_or_else(|| MISSING_MODULE.to_string()),
                favorite: row.favorite,
                stem: brief
                    .map(|brief| preview(&crate::render::html_to_text(&brief.stem), TABLE_PREVIEW_CHARS))
                    .unwrap_or_else(|| MISSING_STEM.to_string()),
                note: preview(&row.content, TABLE_PREVIEW_CHARS),
            }
        })
        .collect())
}

/// 题干 / 模块的批量投影（只取列表要用的两列，不搬整条题目）。
#[derive(Debug, SurrealValue)]
struct QuestionBrief {
    id: RecordId,
    module: String,
    stem: String,
}

/// 一次查完的 `rid_key → 投影` 映射；空 id 列表直接返回，不发空查询。
async fn question_briefs_on(
    client: &Surreal<Any>,
    questions: &[RecordId],
) -> Result<BTreeMap<String, QuestionBrief>> {
    if questions.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows: Vec<QuestionBrief> = client
        .query("SELECT id, module, stem FROM question WHERE id IN $ids")
        .bind(("ids", questions.to_vec()))
        .await?
        .take(0)?;
    Ok(rows
        .into_iter()
        .map(|row| (db::rid_key(&row.id), row))
        .collect())
}

async fn list_flow_on(
    client: &Surreal<Any>,
    args: &[String],
    only_fav: bool,
    out: &mut impl Write,
) -> Result<()> {
    let limit = args
        .first()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20);
    let rows = list_on(client, only_fav, limit).await?;
    if rows.is_empty() {
        if only_fav {
            writeln!(out, "还没有收藏的题。答题时输入 f 收藏当前题。")?;
        } else {
            writeln!(
                out,
                "还没有笔记或收藏。答题时输入 f 收藏、n <文本> 记笔记。"
            )?;
        }
        return Ok(());
    }
    let favs = rows.iter().filter(|r| r.favorite).count();
    let noted = rows.iter().filter(|r| !r.content.is_empty()).count();
    writeln!(out)?;
    crate::ui::rule(
        out,
        if only_fav { "收藏" } else { "笔记与收藏" },
        &format!("{} 条 · 按更新时间倒序", rows.len()),
    )?;
    writeln!(
        out,
        "  {}",
        crate::ui::paint(
            crate::ui::Tone::Dim,
            &format!("收藏 {favs} 条 · 有笔记 {noted} 条")
        )
    )?;
    for (i, row) in rows.iter().enumerate() {
        let mark = if row.favorite { "★" } else { " " };
        match question_on(client, &row.question).await? {
            Some(q) => writeln!(
                out,
                "  {} {} {} {}",
                crate::ui::paint(crate::ui::Tone::Accent, &format!("{:>2}.", i + 1)),
                crate::ui::paint(
                    if row.favorite {
                        crate::ui::Tone::Warn
                    } else {
                        crate::ui::Tone::Dim
                    },
                    &format!("[{mark}]")
                ),
                crate::ui::paint(crate::ui::Tone::Dim, &format!("[{}]", q.module)),
                ui::stem_preview(&q, 46)
            )?,
            None => writeln!(
                out,
                "  {:>2}. [{mark}] [题目缺失] {}",
                i + 1,
                db::rid_key(&row.question)
            )?,
        }
        if !row.content.is_empty() {
            writeln!(
                out,
                "      {} {}",
                crate::ui::paint(crate::ui::Tone::Dim, "笔记"),
                preview(&row.content, 60)
            )?;
        }
    }
    Ok(())
}

async fn handle_answer_meta_on(
    client: &Surreal<Any>,
    device_id: &str,
    question: &RecordId,
    line: &str,
    out: &mut impl Write,
) -> Result<bool> {
    match parse_meta(line) {
        MetaCommand::Ignore => Ok(false),
        MetaCommand::Favorite => {
            let on = toggle_favorite_on(client, question, device_id).await?;
            if on {
                writeln!(out, "已收藏本题（再输 f 取消）")?;
            } else {
                writeln!(out, "已取消收藏")?;
            }
            Ok(true)
        }
        MetaCommand::Note(text) => {
            set_note_on(client, question, device_id, &text).await?;
            if text.is_empty() {
                writeln!(out, "笔记已清空")?;
            } else {
                writeln!(out, "笔记已保存（{} 字）", text.chars().count())?;
            }
            Ok(true)
        }
    }
}

async fn question_on(
    client: &Surreal<Any>,
    id: &RecordId,
) -> Result<Option<shuati_core::model::Question>> {
    Ok(client.select(id.clone()).await?)
}

/// 单行预览：压掉换行、按字符截断
fn preview(text: &str, max_chars: usize) -> String {
    let one_line = text.replace(['\r', '\n'], " ");
    let t = one_line.trim();
    if t.chars().count() <= max_chars {
        return t.to_string();
    }
    let head: String = t.chars().take(max_chars).collect();
    format!("{head}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 线上 v2 schema 原文：内存库跑一遍，保证 SQL 与 SCHEMAFULL 约束一致
    const MIGRATION_V2: &str = include_str!("../../../migrations/shuati/0002_m2_m3_m4.surql");
    /// 多用户：owner 字段（写入要带 owner，测试库也得有这张表结构）
    const MIGRATION_V4: &str = include_str!("../../../migrations/shuati/0004_auth.surql");

    async fn mem_client() -> Surreal<Any> {
        let client = surrealdb::engine::any::connect("mem://")
            .await
            .expect("内存库可用");
        client
            .use_ns("shuati")
            .use_db("note_test")
            .await
            .expect("命名空间可用");
        shuati_core::db::migrate(&client)
            .await
            .expect("v1 基线应用失败");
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
            .query(MIGRATION_V4)
            .await
            .expect("v4 schema 应用失败")
            .check()
            .expect("v4 schema 无错误");
        client
    }

    async fn seed_question(client: &Surreal<Any>, key: &str) -> RecordId {
        client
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

    async fn note_count(client: &Surreal<Any>) -> usize {
        #[derive(SurrealValue)]
        struct Row {
            n: i64,
        }
        let rows: Vec<Row> = client
            .query("SELECT count() AS n FROM note GROUP ALL")
            .await
            .expect("计数失败")
            .take(0)
            .expect("解析计数");
        rows.first().map(|r| r.n as usize).unwrap_or(0)
    }

    // ---------------- 纯逻辑 ----------------

    #[test]
    fn parse_meta_recognizes_favorite_forms() {
        for input in ["f", "F", "fav", "fav ", "favorite", "收藏"] {
            assert_eq!(parse_meta(input), MetaCommand::Favorite, "{input}");
        }
    }

    #[test]
    fn parse_meta_reads_note_text_and_clear() {
        assert_eq!(parse_meta("n 易错题"), MetaCommand::Note("易错题".into()));
        assert_eq!(parse_meta("N 易错题"), MetaCommand::Note("易错题".into()));
        assert_eq!(parse_meta("note 记一下"), MetaCommand::Note("记一下".into()));
        assert_eq!(parse_meta("笔记 记一下"), MetaCommand::Note("记一下".into()));
        // 正文里的英文大小写要原样保留
        assert_eq!(
            parse_meta("n ABC 大写要留住"),
            MetaCommand::Note("ABC 大写要留住".into())
        );
        // 只有关键词 = 清空
        assert_eq!(parse_meta("n"), MetaCommand::Note(String::new()));
        assert_eq!(parse_meta("note"), MetaCommand::Note(String::new()));
        assert_eq!(parse_meta("笔记"), MetaCommand::Note(String::new()));
    }

    #[test]
    fn parse_meta_leaves_normal_answers_alone() {
        for input in ["a", "AC", "s", "q", "", "   ", "1", "答案", "n笔记"] {
            assert_eq!(parse_meta(input), MetaCommand::Ignore, "{input:?}");
        }
    }

    #[test]
    fn preview_collapses_newlines_and_truncates() {
        assert_eq!(preview("第一行\n第二行", 20), "第一行 第二行");
        assert_eq!(preview("一二三四五", 3), "一二三…");
        assert_eq!(preview("  留白  ", 10), "留白");
    }

    // ---------------- 数据库薄层（内存库 + 真实 v2 schema） ----------------

    #[tokio::test]
    async fn toggle_flips_and_keeps_content() {
        let client = mem_client().await;
        let q = seed_question(&client, "q1").await;

        set_note_on(&client, &q, "dev", "先写笔记")
            .await
            .expect("写笔记");
        assert!(
            toggle_favorite_on(&client, &q, "dev")
                .await
                .expect("收藏"),
            "第一次应为已收藏"
        );
        let row = get_on(&client, &q).await.expect("读").expect("存在");
        assert!(row.favorite);
        assert_eq!(row.content, "先写笔记", "收藏不能把笔记抹掉");

        assert!(
            !toggle_favorite_on(&client, &q, "dev")
                .await
                .expect("取消收藏"),
            "第二次应为未收藏"
        );
        assert_eq!(note_count(&client).await, 1, "确定性 id：永远只有一条");
    }

    #[tokio::test]
    async fn set_note_empty_clears_but_keeps_record() {
        let client = mem_client().await;
        let q = seed_question(&client, "q2").await;

        set_note_on(&client, &q, "dev", "记一笔")
            .await
            .expect("写笔记");
        set_note_on(&client, &q, "dev", "").await.expect("清空");
        let row = get_on(&client, &q).await.expect("读").expect("记录保留");
        assert_eq!(row.content, "");
        assert_eq!(note_count(&client).await, 1, "清空不删记录");
        assert!(
            list_on(&client, false, 20).await.expect("列表").is_empty(),
            "清空且未收藏的记录不应出现在列表里"
        );
    }

    #[tokio::test]
    async fn list_filters_empty_and_only_fav() {
        let client = mem_client().await;
        let a = seed_question(&client, "qa").await;
        let b = seed_question(&client, "qb").await;

        toggle_favorite_on(&client, &a, "dev").await.expect("收藏 a");
        set_note_on(&client, &b, "dev", "b 的笔记")
            .await
            .expect("写 b");

        let all = list_on(&client, false, 20).await.expect("全部");
        assert_eq!(all.len(), 2);
        let favs = list_on(&client, true, 20).await.expect("收藏");
        assert_eq!(favs.len(), 1);
        assert_eq!(favs[0].question, a);
    }

    #[tokio::test]
    async fn table_rows_joins_module_and_stem_in_one_query() {
        let client = mem_client().await;
        let q = seed_question(&client, "qt").await;
        toggle_favorite_on(&client, &q, "dev").await.expect("收藏");
        set_note_on(&client, &q, "dev", "记一笔\n第二行")
            .await
            .expect("笔记");

        // 空 id 列表：不发查询，直接空映射（表格屏空表路径）
        assert!(
            question_briefs_on(&client, &[])
                .await
                .expect("空列表")
                .is_empty()
        );

        let db = Db::from_client(client as Surreal<Any>);
        let rows = table_rows(&db, 20).await.expect("表格取数");
        assert_eq!(rows.len(), 1, "一条收藏即一行");
        let row = &rows[0];
        assert_eq!(row.module, "常识判断", "模块由批量查询补齐");
        assert!(row.favorite, "收藏位来自 note 记录");
        assert_eq!(
            row.stem, "洲际导弹通常指射程大于 8000 公里的导弹。",
            "题干应去掉 HTML 标签"
        );
        assert_eq!(row.note, "记一笔 第二行", "笔记应压成单行");
    }

    #[tokio::test]
    async fn handle_meta_consumes_only_meta_lines() {
        let client = mem_client().await;
        let q = seed_question(&client, "q3").await;
        let mut out = Vec::new();

        assert!(
            !handle_answer_meta_on(&client, "dev", &q, "a", &mut out)
                .await
                .expect("普通答案"),
            "普通答案必须交回给判分逻辑"
        );
        assert!(
            handle_answer_meta_on(&client, "dev", &q, "f", &mut out)
                .await
                .expect("收藏"),
            "f 应被消费"
        );
        assert!(
            handle_answer_meta_on(&client, "dev", &q, "n 记住了", &mut out)
                .await
                .expect("写笔记"),
            "n 文本 应被消费"
        );

        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("已收藏本题"), "{text}");
        assert!(text.contains("笔记已保存（3 字）"), "{text}");

        let row = get_on(&client, &q).await.expect("读").expect("存在");
        assert!(row.favorite);
        assert_eq!(row.content, "记住了");
    }

    #[tokio::test]
    async fn list_flow_reports_empty_state_and_rows() {
        let client = mem_client().await;
        let q = seed_question(&client, "q4").await;

        let mut out = Vec::new();
        list_flow_on(&client, &[], true, &mut out)
            .await
            .expect("空收藏");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("还没有收藏的题"), "{text}");

        toggle_favorite_on(&client, &q, "dev").await.expect("收藏");
        set_note_on(&client, &q, "dev", "这题记「东风」")
            .await
            .expect("笔记");
        let mut out = Vec::new();
        list_flow_on(&client, &[], false, &mut out)
            .await
            .expect("列出");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("收藏 1 条 · 有笔记 1 条"), "{text}");
        assert!(text.contains("[★] [常识判断]"), "{text}");
        assert!(text.contains("笔记 这题记「东风」"), "{text}");
    }
}
