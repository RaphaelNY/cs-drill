//! 重复题合并 **dry-run**：只出「合并计划 + 引用改写清单 + 影响面」，一行数据都不改。
//!
//! ## 一组怎么定义
//! `question.dup_candidates` 是一张有向的「疑似重复」图：A 的候选里有 B，B 的候选里
//! 可能还有 C，而 A 与 C 之间根本没有边。所以「一组」是这张图的**连通分量**——并查集
//! 把 A→B、B→C 并成同一组，不按单条记录各算一组；两条边不相连的分量互不干扰。
//! 分量里少于 2 条记录算不上组（没有可合并对象），自环与指向未知 id 的候选直接忽略。
//!
//! ## keeper（保留者）规则
//! 1. `sources` 条数多者优先——来源多说明覆盖的卷更多，删它掉的线索更多；
//! 2. 条数相同时比 `weight`（出现于多少卷），高者优先；
//! 3. 仍相同则 `id` 字典序最小者优先。
//!
//! 三条规则构成全序，同输入必得同输出，`plan_groups` 的结果按 keeper id 排序。
//!
//! ## 5 类引用为什么都要改写
//! 合并 = 删掉 drop 记录、把它身上的一切挂到 keep 上。只要有一处引用还指着被删记录，
//! 那一处就断链（`SELECT` 取回空、复习调度找不到题、套卷里少一道题）：
//!
//! - `attempt.question` 逐行改写，否则作答历史丢题；
//! - `review_item.question` / `note.question` 逐行改写，理由同上，且它们带唯一索引；
//! - `practice_session.questions` 是会话队列的**数组快照**：drop 换成 keep 之后必须
//!   去重，否则卷内同时含 keep 与 drop 时同一题在队列里出现两次；
//! - `exam_paper.questions` 同理，去重后还要核对 `question_count`。
//!
//! 保留者自身还要并账：`sources` 去重保序、`weight` 求和、`tags` 去重保序。
//!
//! ## 唯一索引为什么会撞
//! `review_item.question` 与 `note.question` 都是 UNIQUE。若同一组里 keep 和某个 drop
//! 都已经有 `review_item`，`SET question = $keep` 会把两行改成同一个 question → 唯一
//! 索引拒绝整条语句。正确顺序是**先合并两行状态再删多余项**：复习记录取更靠后的调度
//! 状态（ease / interval / repetitions / lapses / due_at），笔记合并正文后只留一行。
//! 本工具把这类组单独列出（按当前线上库应为 0 组，但必须能算）。
//!
//! ## 边界
//! 本文件**只读**：只有 `SELECT`，唯一的写入是 `dups json <path>` 的计划文件。真正的
//! 合并（删记录 + 逐表改写引用 + 并账）属于**人工确认后的独立动作**，不由本命令触发，
//! 也不在本文件内实现；本工具的价值是把「会动多少行、哪里会撞索引、哪一组保留谁」在
//! 动手之前算清楚并存档。

use std::collections::{HashMap, HashSet};
use std::io::Write;

use anyhow::{Context, Result};
use serde::Serialize;
use shuati_core::model::Source;
use surrealdb::engine::any::Any;
use surrealdb::types::{RecordId, SurrealValue};
use surrealdb::Surreal;

use crate::db::{self, Db};
use crate::ui;

/// `dups` 默认列出的组数
const DEFAULT_LIMIT: usize = 20;

// ---------------------------------------------------------------- 纯逻辑

/// 一条疑似重复记录的中间形态（纯逻辑用，不碰数据库）。
///
/// `id` 是 `db::rid_key` 的字符串形态（`question:xxx`）；`sources` 已序列化成
/// `"year|region|paper|seq"`，便于去重与断言。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DupRow {
    pub id: String,
    pub sources: Vec<String>,
    pub weight: i64,
    pub tags: Vec<String>,
    pub dup_candidates: Vec<String>,
}

/// 一组的合并计划：保留谁、并掉谁、并账之后长什么样。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Candidate {
    pub keep: String,
    pub drop: Vec<String>,
    pub merged_sources: Vec<String>,
    pub merged_weight: i64,
    pub merged_tags: Vec<String>,
}

/// 把 `dup_candidates` 图切成连通分量，逐组算合并计划。
///
/// 输出按 keeper id 升序，组内 `drop` 按 id 升序——同输入必得同输出。空输入返回空。
pub fn plan_groups(rows: &[DupRow]) -> Vec<Candidate> {
    if rows.len() < 2 {
        return Vec::new();
    }

    let index: HashMap<&str, usize> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| (row.id.as_str(), i))
        .collect();
    let mut parent: Vec<usize> = (0..rows.len()).collect();
    for (i, row) in rows.iter().enumerate() {
        for cand in &row.dup_candidates {
            // 指向未知 id（或自己）的候选不产生边：它没法参与合并
            if let Some(&j) = index.get(cand.as_str()) {
                union(&mut parent, i, j);
            }
        }
    }

    let mut components: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..rows.len() {
        let root = find(&mut parent, i);
        components.entry(root).or_default().push(i);
    }

    let mut plans: Vec<Candidate> = Vec::new();
    for members in components.values() {
        if members.len() < 2 {
            continue; // 单条记录没有可合并对象
        }
        let mut group: Vec<DupRow> = members.iter().map(|&i| rows[i].clone()).collect();
        group.sort_by(|a, b| a.id.cmp(&b.id));
        let keeper = pick_keeper(&group).clone();

        let mut drop_ids: Vec<String> = Vec::new();
        let mut drop_sources: Vec<Vec<String>> = Vec::new();
        let mut drop_tags: Vec<Vec<String>> = Vec::new();
        let mut merged_weight = keeper.weight;
        for row in &group {
            if row.id == keeper.id {
                continue;
            }
            drop_ids.push(row.id.clone());
            drop_sources.push(row.sources.clone());
            drop_tags.push(row.tags.clone());
            merged_weight += row.weight;
        }

        plans.push(Candidate {
            merged_sources: merge_union(&keeper.sources, &drop_sources),
            merged_tags: merge_union(&keeper.tags, &drop_tags),
            merged_weight,
            keep: keeper.id,
            drop: drop_ids,
        });
    }

    plans.sort_by(|a, b| a.keep.cmp(&b.keep));
    plans
}

/// 去重保序并集：先按 `keep` 的顺序，再按 `drops` 各自的顺序追加未见过的项。
pub fn merge_union(keep: &[String], drops: &[Vec<String>]) -> Vec<String> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut merged: Vec<String> = Vec::new();
    for item in keep.iter().chain(drops.iter().flatten()) {
        if seen.insert(item.as_str()) {
            merged.push(item.clone());
        }
    }
    merged
}

/// 组内保留者：`sources` 多者 → `weight` 高者 → `id` 字典序最小者。
///
/// 三条规则构成全序，结果与入参顺序无关；`group` 不得为空（重复组至少两条记录）。
pub fn pick_keeper(group: &[DupRow]) -> &DupRow {
    group
        .iter()
        .min_by(|a, b| {
            b.sources
                .len()
                .cmp(&a.sources.len())
                .then_with(|| b.weight.cmp(&a.weight))
                .then_with(|| a.id.cmp(&b.id))
        })
        .expect("重复组至少有一条记录：pick_keeper 不接受空组")
}

fn find(parent: &mut [usize], mut x: usize) -> usize {
    while parent[x] != x {
        parent[x] = parent[parent[x]]; // 路径减半
        x = parent[x];
    }
    x
}

fn union(parent: &mut [usize], a: usize, b: usize) {
    let (ra, rb) = (find(parent, a), find(parent, b));
    if ra != rb {
        parent[rb] = ra;
    }
}

// ---------------------------------------------------------------- 只读查询

/// 疑似重复记录（`dup_candidates` 非空的题）——本工具唯一的题目来源。
const SQL_LOAD: &str = "SELECT id, sources, weight, tags, dup_candidates FROM question \
     WHERE array::len(dup_candidates) > 0";
/// 标量外键：一行一次改写。
const SQL_ATTEMPT: &str = "SELECT question FROM attempt WHERE question IN $ids";
const SQL_REVIEW_ITEM: &str = "SELECT question FROM review_item WHERE question IN $ids";
const SQL_NOTE: &str = "SELECT question FROM note WHERE question IN $ids";
/// 数组快照：一行可能命中多个 drop。`array::intersect` 在 4.0.1 上要求右侧是 record
/// 值（`.bind` 传 `Vec<RecordId>` 正好满足；传字符串数组会静默不匹配）。
const SQL_PRACTICE_SESSION: &str =
    "SELECT questions FROM practice_session WHERE array::len(array::intersect(questions, $ids)) > 0";
const SQL_EXAM_PAPER: &str =
    "SELECT questions FROM exam_paper WHERE array::len(array::intersect(questions, $ids)) > 0";

#[derive(Debug, SurrealValue)]
struct QuestionRow {
    id: RecordId,
    sources: Vec<Source>,
    weight: i64,
    tags: Vec<String>,
    dup_candidates: Vec<RecordId>,
}

#[derive(Debug, SurrealValue)]
struct ScalarRefRow {
    question: RecordId,
}

#[derive(Debug, SurrealValue)]
struct ArrayRefRow {
    questions: Vec<RecordId>,
}

/// 5 张引用表的命中行（只读快照）：标量表存 question，数组表存整份 questions。
#[derive(Debug, Default)]
struct RefSnapshot {
    attempt: Vec<RecordId>,
    review_item: Vec<RecordId>,
    note: Vec<RecordId>,
    practice_session: Vec<Vec<RecordId>>,
    exam_paper: Vec<Vec<RecordId>>,
}

/// 一张表的影响面。`rows` = 需要改写的**行**数（只数指向 drop 的）；
/// `per_group[i]` = 第 i 组命中的行数。同一行若同时含两组的 drop，两组各计一次，
/// 所以 `per_group` 之和可能大于 `rows`。
#[derive(Debug, Clone, Serialize)]
struct TableHits {
    table: &'static str,
    rows: i64,
    per_group: Vec<i64>,
}

/// 唯一索引冲突：同一组里 keep 与这些 drop 在 `review_item` / `note` 上都有行。
#[derive(Debug, Clone, Serialize)]
struct ConflictEntry {
    keep: String,
    review_item: Vec<String>,
    note: Vec<String>,
}

#[derive(Debug, Serialize)]
struct PlanSummary {
    groups: usize,
    records: usize,
    reducible: usize,
}

/// `dups json <path>` 落盘的完整计划（**不是**数据库写入）。
#[derive(Debug, Serialize)]
struct PlanFile {
    generated_at: String,
    dry_run: bool,
    group_rule: &'static str,
    keeper_rule: &'static str,
    summary: PlanSummary,
    groups: Vec<Candidate>,
    references: Vec<TableHits>,
    conflicts: Vec<ConflictEntry>,
}

const GROUP_RULE: &str =
    "dup_candidates 连成的连通分量：A→B、B→C 并为同一组；单条记录不成组，自环与未知 id 忽略";
const KEEPER_RULE: &str = "sources 条数多者优先 → weight 高者 → id 字典序最小";

const RISK_BULLETS: [&str; 3] = [
    "review_item.question / note.question 是 UNIQUE：同组 keep 与 drop 都有行时直接改写会撞索引，必须先合并状态再删多余项。",
    "数组快照必须去重：卷/会话里同时含 keep 与 drop 时，替换后会出现两个相同 id。",
    "去重会缩短 questions 数组：active 会话的 cursor 必须按被删位置回退，否则续刷会跳题或重题。",
];

/// 打印出来的「改写动作」只是说明书，本文件不执行任何写语句。
fn action_for(table: &str) -> &'static str {
    match table {
        "attempt" => "逐行改写：attempt SET question = $keep WHERE question = $dropped",
        "review_item" => {
            "逐行改写且先合并状态：review_item SET question = $keep WHERE question = $dropped（UNIQUE）"
        }
        "note" => "逐行改写且先合并正文：note SET question = $keep WHERE question = $dropped（UNIQUE）",
        "practice_session" => {
            "数组快照：questions 内 drop → keep 后去重，active 会话按删位回退 cursor"
        }
        "exam_paper" => "数组快照：questions 内 drop → keep 后去重，并核对 question_count",
        _ => "",
    }
}

enum Mode {
    /// 默认只列前 `DEFAULT_LIMIT` 组
    List,
    All,
    Json(String),
}

fn parse_mode(args: &[String]) -> std::result::Result<Mode, String> {
    match args.first().map(String::as_str) {
        None => Ok(Mode::List),
        Some("all") => Ok(Mode::All),
        Some("json") => match args.get(1) {
            Some(path) if !path.trim().is_empty() => Ok(Mode::Json(path.clone())),
            _ => Err("用法：dups json <路径>（例：dups json /tmp/dup-plan.json）".into()),
        },
        Some(other) => Err(format!(
            "未知参数 {other:?}；用法：dups / dups all / dups json <路径>"
        )),
    }
}

// ---------------------------------------------------------------- 命令入口

/// `dups` / `dups all` / `dups json <path>`：算合并计划与影响面，**不写数据库**。
pub async fn flow(db: &Db, args: &[String], out: &mut impl Write) -> anyhow::Result<()> {
    plan_on(db.client(), args, out).await
}

/// `flow` 的实现体：只接连接引用，测试里换成 `mem://` 内嵌库即可驱动。
async fn plan_on(
    client: &Surreal<Any>,
    args: &[String],
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let mode = match parse_mode(args) {
        Ok(mode) => mode,
        Err(usage) => {
            writeln!(out, "{usage}")?;
            return Ok(());
        }
    };

    // ---- 读题：只读 SELECT，分组与并账全在内存里做 ----
    let raw: Vec<QuestionRow> = client
        .query(SQL_LOAD)
        .await
        .context("读取 question.dup_candidates 失败")?
        .take(0)
        .context("解析 question.dup_candidates 失败")?;

    let mut id_by_key: HashMap<String, RecordId> = HashMap::with_capacity(raw.len());
    let mut rows: Vec<DupRow> = Vec::with_capacity(raw.len());
    for row in raw {
        let key = db::rid_key(&row.id);
        id_by_key.insert(key.clone(), row.id);
        rows.push(DupRow {
            id: key,
            sources: row.sources.iter().map(source_key).collect(),
            weight: row.weight,
            tags: row.tags,
            dup_candidates: row.dup_candidates.iter().map(db::rid_key).collect(),
        });
    }

    // 指向「dup_candidates 为空」的记录的边：那条记录没被标成疑似重复，无法参与合并
    let known: HashSet<&str> = rows.iter().map(|row| row.id.as_str()).collect();
    let dangling = rows
        .iter()
        .flat_map(|row| row.dup_candidates.iter())
        .filter(|cand| !known.contains(cand.as_str()))
        .count();

    let groups = plan_groups(&rows);
    let records: usize = groups.iter().map(|c| c.drop.len() + 1).sum();
    let reducible: usize = groups.iter().map(|c| c.drop.len()).sum();
    let group_count = groups.len();

    // ---- 引用影响面：5 张表各查一次，按组归属在内存里统计 ----
    let mut all_ids: Vec<RecordId> = Vec::with_capacity(records);
    for cand in &groups {
        for key in std::iter::once(&cand.keep).chain(cand.drop.iter()) {
            if let Some(id) = id_by_key.get(key) {
                all_ids.push(id.clone());
            }
        }
    }
    let lookup = build_lookup(&groups);
    let snapshot = read_refs(client, &all_ids).await?;

    let (attempt_rows, attempt_per_group) = count_scalar(&snapshot.attempt, &lookup, group_count);
    let (review_rows, review_per_group) =
        count_scalar(&snapshot.review_item, &lookup, group_count);
    let (note_rows, note_per_group) = count_scalar(&snapshot.note, &lookup, group_count);
    let (session_rows, session_per_group) =
        count_array(&snapshot.practice_session, &lookup, group_count);
    let (paper_rows, paper_per_group) = count_array(&snapshot.exam_paper, &lookup, group_count);

    let hits = vec![
        TableHits {
            table: "attempt",
            rows: attempt_rows,
            per_group: attempt_per_group,
        },
        TableHits {
            table: "review_item",
            rows: review_rows,
            per_group: review_per_group,
        },
        TableHits {
            table: "note",
            rows: note_rows,
            per_group: note_per_group,
        },
        TableHits {
            table: "practice_session",
            rows: session_rows,
            per_group: session_per_group,
        },
        TableHits {
            table: "exam_paper",
            rows: paper_rows,
            per_group: paper_per_group,
        },
    ];
    let conflicts = find_conflicts(&groups, &snapshot.review_item, &snapshot.note);

    // ---- 输出 ----
    crate::ui::rule(out, "重复题合并计划", "dry-run · 只读，不写库")?;
    writeln!(
        out,
        "  重复组 {} · 涉及 {} 条记录 · 可减少 {} 条题目",
        crate::ui::paint(crate::ui::Tone::Title, &group_count.to_string()),
        records,
        crate::ui::paint(crate::ui::Tone::Accent, &reducible.to_string())
    )?;
    if dangling > 0 {
        writeln!(
            out,
            "提示：{dangling} 条 dup_candidates 指向未标记为疑似重复的记录，不参与分组。"
        )?;
    }

    if groups.is_empty() {
        writeln!(out, "（question.dup_candidates 里没有成组的重复题）")?;
    } else {
        let limit = match mode {
            Mode::All => groups.len(),
            _ => DEFAULT_LIMIT,
        };
        print_groups(out, &groups, limit)?;
    }

    print_references(out, &hits)?;
    print_conflicts(out, &conflicts)?;

    writeln!(out, "\n本工具只出计划，不改库；真正合并属于人工确认后的独立动作。")?;

    if let Mode::Json(path) = &mode {
        let plan = PlanFile {
            generated_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            dry_run: true,
            group_rule: GROUP_RULE,
            keeper_rule: KEEPER_RULE,
            summary: PlanSummary {
                groups: group_count,
                records,
                reducible,
            },
            groups,
            references: hits,
            conflicts,
        };
        let text = serde_json::to_string_pretty(&plan).context("序列化合并计划失败")?;
        std::fs::write(path, &text).with_context(|| format!("写计划文件 {path} 失败"))?;
        writeln!(
            out,
            "计划已写入 {path}（{}，{group_count} 组 / 待合并 {reducible} 条）",
            human_size(text.len())
        )?;
    }

    Ok(())
}

/// sources 序列化成 `year|region|paper|seq`，便于去重与断言。
fn source_key(source: &Source) -> String {
    format!(
        "{}|{}|{}|{}",
        source.year, source.region, source.paper, source.seq
    )
}

/// `question:xxx` → (组下标, 是否 drop)。keep 也进表：唯一索引冲突要判断「keep 是否已有行」。
///
/// 键用 `db::rid_key` 的字符串形态而不是 `RecordId`：`RecordId` 内部带可变容器，
/// 不适合直接做哈希键（clippy 的 `mutable_key_type`），字符串既稳又便宜。
fn build_lookup(groups: &[Candidate]) -> HashMap<String, (usize, bool)> {
    let mut lookup: HashMap<String, (usize, bool)> = HashMap::new();
    for (gi, cand) in groups.iter().enumerate() {
        lookup.insert(cand.keep.clone(), (gi, false));
        for key in &cand.drop {
            lookup.insert(key.clone(), (gi, true));
        }
    }
    lookup
}

/// 5 张引用表各查一次（都是 SELECT）；`ids` 为空时直接返回空快照，不发无意义查询。
async fn read_refs(client: &Surreal<Any>, ids: &[RecordId]) -> Result<RefSnapshot> {
    if ids.is_empty() {
        return Ok(RefSnapshot::default());
    }
    Ok(RefSnapshot {
        attempt: scalar_refs(client, SQL_ATTEMPT, ids).await?,
        review_item: scalar_refs(client, SQL_REVIEW_ITEM, ids).await?,
        note: scalar_refs(client, SQL_NOTE, ids).await?,
        practice_session: array_refs(client, SQL_PRACTICE_SESSION, ids).await?,
        exam_paper: array_refs(client, SQL_EXAM_PAPER, ids).await?,
    })
}

async fn scalar_refs(client: &Surreal<Any>, sql: &str, ids: &[RecordId]) -> Result<Vec<RecordId>> {
    let rows: Vec<ScalarRefRow> = client
        .query(sql)
        .bind(("ids", ids.to_vec()))
        .await
        .with_context(|| format!("查询引用表失败：{sql}"))?
        .take(0)
        .with_context(|| format!("解析引用表失败：{sql}"))?;
    Ok(rows.into_iter().map(|row| row.question).collect())
}

async fn array_refs(
    client: &Surreal<Any>,
    sql: &str,
    ids: &[RecordId],
) -> Result<Vec<Vec<RecordId>>> {
    let rows: Vec<ArrayRefRow> = client
        .query(sql)
        .bind(("ids", ids.to_vec()))
        .await
        .with_context(|| format!("查询数组快照失败：{sql}"))?
        .take(0)
        .with_context(|| format!("解析数组快照失败：{sql}"))?;
    Ok(rows.into_iter().map(|row| row.questions).collect())
}

/// 标量外键统计：只数指向 drop 的行（keep 的行不需要改写）。
fn count_scalar(
    hits: &[RecordId],
    lookup: &HashMap<String, (usize, bool)>,
    groups: usize,
) -> (i64, Vec<i64>) {
    let mut per_group = vec![0i64; groups];
    let mut rows = 0i64;
    for hit in hits {
        if let Some(&(gi, true)) = lookup.get(&db::rid_key(hit)) {
            rows += 1;
            per_group[gi] += 1;
        }
    }
    (rows, per_group)
}

/// 数组快照统计：一行只算一次改写，即使它命中同组的多个 drop。
fn count_array(
    hits: &[Vec<RecordId>],
    lookup: &HashMap<String, (usize, bool)>,
    groups: usize,
) -> (i64, Vec<i64>) {
    let mut per_group = vec![0i64; groups];
    let mut rows = 0i64;
    for questions in hits {
        let mut touched: Vec<usize> = Vec::new();
        for q in questions {
            if let Some(&(gi, true)) = lookup.get(&db::rid_key(q)) {
                if !touched.contains(&gi) {
                    touched.push(gi);
                }
            }
        }
        if touched.is_empty() {
            continue;
        }
        rows += 1;
        for gi in touched {
            per_group[gi] += 1;
        }
    }
    (rows, per_group)
}

/// 唯一索引冲突：keep 与某 drop 在同一张 UNIQUE 表上都有行。
fn find_conflicts(
    groups: &[Candidate],
    review_hits: &[RecordId],
    note_hits: &[RecordId],
) -> Vec<ConflictEntry> {
    let review: HashSet<String> = review_hits.iter().map(db::rid_key).collect();
    let note: HashSet<String> = note_hits.iter().map(db::rid_key).collect();
    let mut conflicts = Vec::new();
    for cand in groups {
        let keep_in_review = review.contains(&cand.keep);
        let keep_in_note = note.contains(&cand.keep);
        if !keep_in_review && !keep_in_note {
            continue;
        }
        let mut review_drops = Vec::new();
        let mut note_drops = Vec::new();
        for key in &cand.drop {
            if keep_in_review && review.contains(key) {
                review_drops.push(key.clone());
            }
            if keep_in_note && note.contains(key) {
                note_drops.push(key.clone());
            }
        }
        if !review_drops.is_empty() || !note_drops.is_empty() {
            conflicts.push(ConflictEntry {
                keep: cand.keep.clone(),
                review_item: review_drops,
                note: note_drops,
            });
        }
    }
    conflicts
}

fn print_groups(out: &mut impl Write, groups: &[Candidate], limit: usize) -> std::io::Result<()> {
    let shown = groups.len().min(limit);
    let keep_width = groups
        .iter()
        .take(shown)
        .map(|c| ui::display_width(&c.keep))
        .max()
        .unwrap_or(0)
        .max(ui::display_width("保留者"));
    if shown < groups.len() {
        crate::ui::section(out, &format!("明细（前 {shown} 组 / 共 {} 组）", groups.len()))?;
    } else {
        crate::ui::section(out, &format!("明细（全部 {} 组）", groups.len()))?;
    }
    writeln!(
        out,
        "  {}  {}  {}  {}  {}  被合并者",
        ui::pad_display_right("序号", 4),
        ui::pad_display("保留者", keep_width),
        ui::pad_display_right("源数", 4),
        ui::pad_display_right("权重", 4),
        ui::pad_display_right("tags", 4)
    )?;
    for (i, cand) in groups.iter().take(shown).enumerate() {
        writeln!(
            out,
            "  {}  {}  {}  {}  {}  {}",
            ui::pad_display_right(&(i + 1).to_string(), 4),
            ui::pad_display(&cand.keep, keep_width),
            ui::pad_display_right(&cand.merged_sources.len().to_string(), 4),
            ui::pad_display_right(&cand.merged_weight.to_string(), 4),
            ui::pad_display_right(&cand.merged_tags.len().to_string(), 4),
            short_drops(&cand.drop)
        )?;
    }
    Ok(())
}

fn print_references(out: &mut impl Write, hits: &[TableHits]) -> std::io::Result<()> {
    let name_width = hits
        .iter()
        .map(|h| ui::display_width(h.table))
        .max()
        .unwrap_or(0)
        .max(ui::display_width("practice_session"));
    crate::ui::section(out, "引用改写清单（只读统计，未执行）")?;
    for hit in hits {
        writeln!(
            out,
            "  {}  {} 行  {}",
            ui::pad_display(hit.table, name_width),
            ui::pad_display_right(&hit.rows.to_string(), 4),
            action_for(hit.table)
        )?;
    }
    let total: i64 = hits.iter().map(|h| h.rows).sum();
    writeln!(
        out,
        "  {} {}",
        crate::ui::paint(
            if total > 0 {
                crate::ui::Tone::Warn
            } else {
                crate::ui::Tone::Dim
            },
            &format!("合计 {total} 行")
        ),
        crate::ui::paint(
            crate::ui::Tone::Dim,
            &format!("引用需改写（跨 {} 张表；数组快照一行一改）", hits.len())
        )
    )?;
    Ok(())
}

/// 被合并者列表：最多显示 2 条，其余折成 `…+N`（否则 10 条一组会把表格撑成面条）
fn short_drops(drops: &[String]) -> String {
    const MAX_SHOWN: usize = 2;
    if drops.len() <= MAX_SHOWN {
        return drops.join(", ");
    }
    format!(
        "{}, …+{}",
        drops[..MAX_SHOWN].join(", "),
        drops.len() - MAX_SHOWN
    )
}

fn print_conflicts(out: &mut impl Write, conflicts: &[ConflictEntry]) -> std::io::Result<()> {
    crate::ui::section(out, "风险提示")?;
    for bullet in RISK_BULLETS {
        writeln!(
            out,
            "  {} {bullet}",
            crate::ui::paint(crate::ui::Tone::Warn, "·")
        )?;
    }
    if conflicts.is_empty() {
        writeln!(
            out,
            "\n唯一索引潜在冲突组：0 组（review_item / note 都还没有同组 keep+drop 共存）"
        )?;
        return Ok(());
    }
    writeln!(out, "\n唯一索引潜在冲突组：{} 组", conflicts.len())?;
    for entry in conflicts {
        if !entry.review_item.is_empty() {
            writeln!(
                out,
                "  · review_item：保留者 {} 已被引用，且 {} 也有行 → 先合并复习状态再删多余项",
                entry.keep,
                entry.review_item.join(", ")
            )?;
        }
        if !entry.note.is_empty() {
            writeln!(
                out,
                "  · note：保留者 {} 已被引用，且 {} 也有行 → 先合并正文再删多余项",
                entry.keep,
                entry.note.join(", ")
            )?;
        }
    }
    Ok(())
}

fn human_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

// ---------------------------------------------------------------- 测试

#[cfg(test)]
mod tests {
    use super::*;
    use surrealdb::engine::any::connect;

    /// 测试只抄 0002 里本工具碰到的表；不依赖 0001_baseline.surql（M1 正在被改写）。
    /// `review_item.question` / `note.question` 的 UNIQUE 必须保留——冲突判定靠它。
    const TEST_SCHEMA: &str = r#"
DEFINE TABLE IF NOT EXISTS question SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS module ON question TYPE string;
DEFINE FIELD IF NOT EXISTS qtype ON question TYPE string;
DEFINE FIELD IF NOT EXISTS stem ON question TYPE string;
DEFINE FIELD IF NOT EXISTS options ON question TYPE array<object>;
DEFINE FIELD IF NOT EXISTS options.*.key ON question TYPE string;
DEFINE FIELD IF NOT EXISTS options.*.text ON question TYPE string;
DEFINE FIELD IF NOT EXISTS answer ON question TYPE array<string>;
DEFINE FIELD IF NOT EXISTS explanation ON question TYPE option<string>;
DEFINE FIELD IF NOT EXISTS sources ON question TYPE array<object>;
DEFINE FIELD IF NOT EXISTS sources.*.year ON question TYPE int;
DEFINE FIELD IF NOT EXISTS sources.*.region ON question TYPE string;
DEFINE FIELD IF NOT EXISTS sources.*.paper ON question TYPE string;
DEFINE FIELD IF NOT EXISTS sources.*.seq ON question TYPE int;
DEFINE FIELD IF NOT EXISTS weight ON question TYPE int;
DEFINE FIELD IF NOT EXISTS tags ON question TYPE array<string>;
DEFINE FIELD IF NOT EXISTS images ON question TYPE array<string>;
DEFINE FIELD IF NOT EXISTS hash ON question TYPE string;
DEFINE FIELD IF NOT EXISTS dup_candidates ON question TYPE array;
DEFINE FIELD IF NOT EXISTS qid ON question TYPE option<int>;
DEFINE FIELD IF NOT EXISTS material_id ON question TYPE option<int>;
DEFINE INDEX IF NOT EXISTS idx_question_hash ON question FIELDS hash UNIQUE;

DEFINE TABLE IF NOT EXISTS attempt SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS question ON attempt TYPE record<question>;
DEFINE FIELD IF NOT EXISTS mode ON attempt TYPE string;
DEFINE FIELD IF NOT EXISTS chosen ON attempt TYPE array<string>;
DEFINE FIELD IF NOT EXISTS correct ON attempt TYPE bool;
DEFINE FIELD IF NOT EXISTS elapsed_ms ON attempt TYPE int;
DEFINE FIELD IF NOT EXISTS answered_at ON attempt TYPE datetime;
DEFINE FIELD IF NOT EXISTS created_at ON attempt TYPE datetime;
DEFINE FIELD IF NOT EXISTS updated_at ON attempt TYPE datetime;

DEFINE TABLE IF NOT EXISTS review_item SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS question ON review_item TYPE record<question>;
DEFINE FIELD IF NOT EXISTS state ON review_item TYPE string;
DEFINE FIELD IF NOT EXISTS ease ON review_item TYPE float;
DEFINE FIELD IF NOT EXISTS interval_days ON review_item TYPE float;
DEFINE FIELD IF NOT EXISTS repetitions ON review_item TYPE int;
DEFINE FIELD IF NOT EXISTS lapses ON review_item TYPE int;
DEFINE FIELD IF NOT EXISTS due_at ON review_item TYPE datetime;
DEFINE FIELD IF NOT EXISTS wrong_count ON review_item TYPE int;
DEFINE FIELD IF NOT EXISTS created_at ON review_item TYPE datetime;
DEFINE FIELD IF NOT EXISTS updated_at ON review_item TYPE datetime;
DEFINE INDEX IF NOT EXISTS idx_review_item_question ON review_item FIELDS question UNIQUE;

DEFINE TABLE IF NOT EXISTS note SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS question ON note TYPE record<question>;
DEFINE FIELD IF NOT EXISTS favorite ON note TYPE bool;
DEFINE FIELD IF NOT EXISTS content ON note TYPE string;
DEFINE FIELD IF NOT EXISTS created_at ON note TYPE datetime;
DEFINE FIELD IF NOT EXISTS updated_at ON note TYPE datetime;
DEFINE INDEX IF NOT EXISTS idx_note_question ON note FIELDS question UNIQUE;

DEFINE TABLE IF NOT EXISTS practice_session SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS mode ON practice_session TYPE string;
DEFINE FIELD IF NOT EXISTS status ON practice_session TYPE string;
DEFINE FIELD IF NOT EXISTS question_count ON practice_session TYPE int;
DEFINE FIELD IF NOT EXISTS questions ON practice_session TYPE array<record<question>>;
DEFINE FIELD IF NOT EXISTS cursor ON practice_session TYPE int;
DEFINE FIELD IF NOT EXISTS started_at ON practice_session TYPE datetime;
DEFINE FIELD IF NOT EXISTS created_at ON practice_session TYPE datetime;
DEFINE FIELD IF NOT EXISTS updated_at ON practice_session TYPE datetime;

DEFINE TABLE IF NOT EXISTS exam_paper SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS title ON exam_paper TYPE string;
DEFINE FIELD IF NOT EXISTS year ON exam_paper TYPE int;
DEFINE FIELD IF NOT EXISTS region ON exam_paper TYPE string;
DEFINE FIELD IF NOT EXISTS question_count ON exam_paper TYPE int;
DEFINE FIELD IF NOT EXISTS questions ON exam_paper TYPE array<record<question>>;
DEFINE FIELD IF NOT EXISTS created_at ON exam_paper TYPE datetime;
DEFINE FIELD IF NOT EXISTS updated_at ON exam_paper TYPE datetime;
"#;

    fn row(
        id: &str,
        sources: &[&str],
        weight: i64,
        tags: &[&str],
        cands: &[&str],
    ) -> DupRow {
        DupRow {
            id: id.to_string(),
            sources: sources.iter().map(|s| s.to_string()).collect(),
            weight,
            tags: tags.iter().map(|s| s.to_string()).collect(),
            dup_candidates: cands.iter().map(|s| s.to_string()).collect(),
        }
    }

    // ---------------- 纯逻辑 ----------------

    #[test]
    fn plan_groups_merges_chains_into_one_component() {
        // a→b、b→c 是一条链：三条记录一组；d→e 是另一条互不相连的边
        let rows = vec![
            row(
                "question:a",
                &["2023|重庆|卷一|1", "2023|重庆|卷二|2"],
                3,
                &["常识"],
                &["question:b"],
            ),
            row(
                "question:b",
                &["2023|重庆|卷二|2"],
                5,
                &["常识", "人文"],
                &["question:a", "question:c"],
            ),
            row("question:c", &["2023|四川|卷三|3"], 1, &[], &["question:b"]),
            row("question:d", &["2024|国考|卷一|1"], 2, &[], &["question:e"]),
            row("question:e", &["2024|国考|卷二|2"], 2, &[], &["question:d"]),
        ];
        let plans = plan_groups(&rows);
        assert_eq!(plans.len(), 2, "两条链必须是两组，不能按单条记录散开");

        let a = &plans[0];
        assert_eq!(a.keep, "question:a", "源数多者保留");
        assert_eq!(a.drop, vec!["question:b", "question:c"]);
        assert_eq!(a.merged_sources.len(), 3, "三份来源去重保序: {:?}", a.merged_sources);
        assert_eq!(a.merged_weight, 9, "weight 求和");
        assert_eq!(a.merged_tags, vec!["常识", "人文"]);

        let b = &plans[1];
        assert_eq!(b.keep, "question:d");
        assert_eq!(b.drop, vec!["question:e"]);
        assert_eq!(b.merged_weight, 4);
    }

    #[test]
    fn plan_groups_ignores_self_loops_and_unknown_ids() {
        let rows = vec![
            row("question:a", &[], 1, &[], &["question:a", "question:ghost"]),
            row("question:b", &[], 1, &[], &["question:c"]),
            row("question:c", &[], 1, &[], &[]),
        ];
        let plans = plan_groups(&rows);
        // a 只有指向自己与未知 id 的边 → 不成组；b/c 是一组
        assert_eq!(plans.len(), 1, "{plans:?}");
        assert_eq!(plans[0].keep, "question:b");
        assert_eq!(plans[0].drop, vec!["question:c"]);
    }

    #[test]
    fn short_drops_folds_long_lists() {
        let two = vec!["a".to_string(), "b".to_string()];
        assert_eq!(short_drops(&two), "a, b");
        let five: Vec<String> = ["a", "b", "c", "d", "e"].iter().map(|s| s.to_string()).collect();
        assert_eq!(short_drops(&five), "a, b, …+3", "超过两条要折叠，避免表格被撑散");
        assert_eq!(short_drops(&[]), "");
    }

    #[test]
    fn plan_groups_empty_and_singletons_are_empty() {
        assert!(plan_groups(&[]).is_empty());
        assert!(plan_groups(&[row("question:a", &[], 1, &[], &[])]).is_empty());
    }

    #[test]
    fn plan_groups_is_deterministic_regardless_of_input_order() {
        let base = vec![
            row("question:a", &["x"], 1, &[], &["question:b"]),
            row("question:b", &["y"], 1, &[], &["question:a"]),
            row("question:c", &["z"], 1, &[], &["question:d"]),
            row("question:d", &["w"], 1, &[], &["question:c"]),
        ];
        let mut shuffled = base.clone();
        shuffled.reverse();
        assert_eq!(plan_groups(&base), plan_groups(&shuffled));
    }

    #[test]
    fn pick_keeper_prefers_sources_then_weight_then_smallest_id() {
        // 规则一：sources 条数多者优先，即使 weight 更低、id 更大
        let group = vec![
            row("question:a", &["s1", "s2"], 1, &[], &[]),
            row("question:b", &["s1"], 9, &[], &[]),
        ];
        assert_eq!(pick_keeper(&group).id, "question:a");

        // 规则二：条数相同比 weight，高者优先（id 更大也照样保留）
        let group = vec![
            row("question:a", &["s1"], 2, &[], &[]),
            row("question:b", &["s1"], 7, &[], &[]),
        ];
        assert_eq!(pick_keeper(&group).id, "question:b");

        // 规则三：条数与 weight 都相同 → id 字典序最小，且与入参顺序无关
        let group = vec![
            row("question:z", &["s1"], 2, &[], &[]),
            row("question:m", &["s1"], 2, &[], &[]),
            row("question:a", &["s1"], 2, &[], &[]),
        ];
        assert_eq!(pick_keeper(&group).id, "question:a");
        let mut reversed = group.clone();
        reversed.reverse();
        assert_eq!(pick_keeper(&reversed).id, "question:a", "同输入同输出");
    }

    #[test]
    fn merge_union_dedupes_and_keeps_first_seen_order() {
        let keep = vec!["a".to_string(), "b".to_string()];
        let drops = vec![
            vec!["b".to_string(), "c".to_string()],
            vec!["a".to_string(), "d".to_string(), "c".to_string()],
        ];
        assert_eq!(merge_union(&keep, &drops), vec!["a", "b", "c", "d"]);
        assert_eq!(merge_union(&[], &[]), Vec::<String>::new());
        assert_eq!(
            merge_union(&["x".to_string()], &[vec!["x".to_string()]]),
            vec!["x"]
        );
    }

    // ---------------- 内存库：跑一遍 flow 的实现体 ----------------

    async fn client() -> Surreal<Any> {
        let client = connect("mem://").await.expect("内存引擎可用");
        client
            .use_ns("shuati")
            .use_db("dup_dry_run_test")
            .await
            .expect("命名空间可用");
        client
            .query(TEST_SCHEMA)
            .await
            .expect("建表失败")
            .check()
            .expect("schema 无错误");
        client
    }

    /// 5 条疑似重复题：a/b/c 一组（a 源多）、d/e 一组（同源同权 → id 小的 d 保留），
    /// 外加 f：它的候选指向不存在的记录，用来验证悬空引用的容忍。
    const SEED: &str = r#"
CREATE question:a CONTENT { module: '常识判断', qtype: 'single', stem: '<p>A</p>', options: [{ key: 'A', text: '甲' }], answer: ['A'], explanation: NONE, sources: [{ year: 2023, region: '重庆', paper: '卷一', seq: 1 }, { year: 2023, region: '重庆', paper: '卷二', seq: 2 }], weight: 3, tags: ['常识', '人文'], images: [], hash: 'h-a', dup_candidates: [question:b] };
CREATE question:b CONTENT { module: '常识判断', qtype: 'single', stem: '<p>B</p>', options: [{ key: 'A', text: '甲' }], answer: ['A'], explanation: NONE, sources: [{ year: 2023, region: '重庆', paper: '卷一', seq: 1 }], weight: 5, tags: ['常识'], images: [], hash: 'h-b', dup_candidates: [question:a, question:c] };
CREATE question:c CONTENT { module: '常识判断', qtype: 'single', stem: '<p>C</p>', options: [{ key: 'A', text: '甲' }], answer: ['A'], explanation: NONE, sources: [{ year: 2023, region: '四川', paper: '卷三', seq: 3 }], weight: 1, tags: [], images: [], hash: 'h-c', dup_candidates: [question:b] };
CREATE question:d CONTENT { module: '常识判断', qtype: 'single', stem: '<p>D</p>', options: [{ key: 'A', text: '甲' }], answer: ['A'], explanation: NONE, sources: [{ year: 2024, region: '国考', paper: '卷一', seq: 1 }], weight: 2, tags: ['地理'], images: [], hash: 'h-d', dup_candidates: [question:e] };
CREATE question:e CONTENT { module: '常识判断', qtype: 'single', stem: '<p>E</p>', options: [{ key: 'A', text: '甲' }], answer: ['A'], explanation: NONE, sources: [{ year: 2024, region: '国考', paper: '卷二', seq: 2 }], weight: 2, tags: [], images: [], hash: 'h-e', dup_candidates: [question:d] };
CREATE question:f CONTENT { module: '常识判断', qtype: 'single', stem: '<p>F</p>', options: [{ key: 'A', text: '甲' }], answer: ['A'], explanation: NONE, sources: [], weight: 1, tags: [], images: [], hash: 'h-f', dup_candidates: [question:ghost] };

CREATE attempt:1 CONTENT { question: question:b, mode: 'practice', chosen: ['A'], correct: true, elapsed_ms: 10, answered_at: time::now(), created_at: time::now(), updated_at: time::now() };
CREATE attempt:2 CONTENT { question: question:e, mode: 'practice', chosen: ['A'], correct: false, elapsed_ms: 20, answered_at: time::now(), created_at: time::now(), updated_at: time::now() };
CREATE attempt:3 CONTENT { question: question:a, mode: 'practice', chosen: ['A'], correct: true, elapsed_ms: 30, answered_at: time::now(), created_at: time::now(), updated_at: time::now() };

CREATE review_item:1 CONTENT { question: question:a, state: 'review', ease: 2.5, interval_days: 3.0, repetitions: 2, lapses: 0, due_at: time::now(), wrong_count: 1, created_at: time::now(), updated_at: time::now() };
CREATE review_item:2 CONTENT { question: question:b, state: 'learning', ease: 2.3, interval_days: 1.0, repetitions: 1, lapses: 1, due_at: time::now(), wrong_count: 2, created_at: time::now(), updated_at: time::now() };
CREATE review_item:3 CONTENT { question: question:e, state: 'new', ease: 2.5, interval_days: 0.0, repetitions: 0, lapses: 0, due_at: time::now(), wrong_count: 0, created_at: time::now(), updated_at: time::now() };

CREATE note:1 CONTENT { question: question:c, favorite: false, content: '错因 C', created_at: time::now(), updated_at: time::now() };
CREATE note:2 CONTENT { question: question:d, favorite: true, content: '笔记 D', created_at: time::now(), updated_at: time::now() };
CREATE note:3 CONTENT { question: question:e, favorite: false, content: '笔记 E', created_at: time::now(), updated_at: time::now() };

CREATE practice_session:1 CONTENT { mode: 'practice', status: 'finished', question_count: 3, questions: [question:a, question:b, question:zz], cursor: 0, started_at: time::now(), created_at: time::now(), updated_at: time::now() };
CREATE exam_paper:1 CONTENT { title: '卷A', year: 2023, region: '重庆', question_count: 2, questions: [question:b, question:e], created_at: time::now(), updated_at: time::now() };
"#;

    async fn seeded() -> Surreal<Any> {
        let client = client().await;
        client
            .query(SEED)
            .await
            .expect("造数据失败")
            .check()
            .expect("造数据语句无错误");
        client
    }

    async fn run(client: &Surreal<Any>, args: &[&str]) -> String {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let mut buf = Vec::new();
        plan_on(client, &args, &mut buf)
            .await
            .expect("dry-run 不该失败");
        String::from_utf8(buf).expect("UTF-8")
    }

    #[tokio::test]
    async fn flow_reports_groups_and_reference_counts() {
        let text = run(&seeded().await, &[]).await;

        // 总览：a/b/c + d/e 两组，5 条记录，可减少 3 条；f 的悬空候选被忽略
        assert!(
            text.contains("重复组 2 · 涉及 5 条记录 · 可减少 3 条题目"),
            "{text}"
        );
        assert!(text.contains("1 条 dup_candidates 指向未标记为疑似重复的记录"), "{text}");

        // 明细：keeper 与合并后的并账数字
        assert!(text.contains("question:a"), "{text}");
        assert!(text.contains("question:b, question:c"), "{text}");
        assert!(text.contains("question:d"), "{text}");

        // 引用改写清单：每张表只数指向 drop 的行（指向 keep 的 a / d 不算改写）
        assert!(text.contains("attempt"), "{text}");
        assert!(text.contains("practice_session"), "{text}");
        assert!(text.contains("exam_paper"), "{text}");
        assert!(text.contains("合计 8 行"), "{text}");

        // 唯一索引冲突：A 组 keep(a)+drop(b) 都有 review_item；B 组 keep(d)+drop(e) 都有 note
        assert!(text.contains("唯一索引潜在冲突组：2 组"), "{text}");
        assert!(text.contains("review_item：保留者 question:a"), "{text}");
        assert!(text.contains("note：保留者 question:d"), "{text}");
    }

    #[tokio::test]
    async fn flow_json_writes_complete_plan_without_touching_db() {
        let client = seeded().await;
        let path = std::env::temp_dir().join(format!("dup-plan-{}.json", std::process::id()));
        let path_str = path.to_string_lossy().into_owned();
        let text = run(&client, &["json", &path_str]).await;
        assert!(text.contains("计划已写入"), "{text}");

        let written = std::fs::read_to_string(&path).expect("计划文件可读");
        let plan: serde_json::Value = serde_json::from_str(&written).expect("计划是合法 JSON");
        std::fs::remove_file(&path).ok();

        assert_eq!(plan["dry_run"], serde_json::json!(true));
        assert_eq!(plan["summary"]["groups"], serde_json::json!(2));
        assert_eq!(plan["summary"]["records"], serde_json::json!(5));
        assert_eq!(plan["summary"]["reducible"], serde_json::json!(3));

        let groups = plan["groups"].as_array().expect("groups 是数组");
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0]["keep"], serde_json::json!("question:a"));
        assert_eq!(groups[0]["drop"], serde_json::json!(["question:b", "question:c"]));
        assert_eq!(groups[0]["merged_weight"], serde_json::json!(9));
        assert_eq!(
            groups[0]["merged_sources"],
            serde_json::json!([
                "2023|重庆|卷一|1",
                "2023|重庆|卷二|2",
                "2023|四川|卷三|3"
            ])
        );

        let refs = plan["references"].as_array().expect("references 是数组");
        let by_table = |name: &str| {
            refs.iter()
                .find(|r| r["table"] == serde_json::json!(name))
                .unwrap_or_else(|| panic!("缺少引用表 {name}"))
                .clone()
        };
        assert_eq!(by_table("attempt")["rows"], serde_json::json!(2));
        assert_eq!(by_table("attempt")["per_group"], serde_json::json!([1, 1]));
        assert_eq!(by_table("review_item")["rows"], serde_json::json!(2));
        assert_eq!(by_table("note")["rows"], serde_json::json!(2));
        assert_eq!(by_table("practice_session")["rows"], serde_json::json!(1));
        assert_eq!(by_table("practice_session")["per_group"], serde_json::json!([1, 0]));
        assert_eq!(by_table("exam_paper")["rows"], serde_json::json!(1));
        assert_eq!(by_table("exam_paper")["per_group"], serde_json::json!([1, 1]));

        let conflicts = plan["conflicts"].as_array().expect("conflicts 是数组");
        assert_eq!(conflicts.len(), 2);
        assert_eq!(conflicts[0]["keep"], serde_json::json!("question:a"));
        assert_eq!(conflicts[0]["review_item"], serde_json::json!(["question:b"]));
        assert_eq!(conflicts[1]["keep"], serde_json::json!("question:d"));
        assert_eq!(conflicts[1]["note"], serde_json::json!(["question:e"]));

        // 只读：造的数据一行没动
        let counts: Option<CountRow> = client
            .query("SELECT count() AS q FROM question GROUP ALL")
            .await
            .expect("数题失败")
            .take(0)
            .expect("解析失败");
        assert_eq!(counts.map(|c| c.q), Some(6), "dry-run 不许删题");
    }

    #[derive(Debug, SurrealValue)]
    struct CountRow {
        q: i64,
    }

    #[tokio::test]
    async fn flow_handles_empty_bank_without_queries() {
        let text = run(&client().await, &[]).await;
        assert!(
            text.contains("重复组 0 · 涉及 0 条记录 · 可减少 0 条题目"),
            "{text}"
        );
        assert!(text.contains("唯一索引潜在冲突组：0 组"), "{text}");
        assert!(text.contains("合计 0 行"), "{text}");
    }

    /// 线上只读实测：需要 `SHUATI_DB_USER` / `SHUATI_DB_PASS`（`SHUATI_DB_URL` 指向自己的库）。
    ///
    /// 只跑 `dups` 的只读路径并把报告打出来，供人工核对影响面；不写库、不断言具体数字
    /// （题库会继续变），因此默认 `#[ignore]`，要手动跑：
    /// `cargo test -p shuati-cli --lib --offline live_readonly -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "需要线上凭据，且默认不连线上库"]
    async fn live_readonly_report() {
        let cfg = crate::config::Config::from_env().expect("需要 SHUATI_DB_USER / SHUATI_DB_PASS");
        let db = crate::db::connect(&cfg.url, &cfg.ns, &cfg.db, &cfg.user, &cfg.pass, cfg.auth, &cfg.access)
            .await
            .expect("连接线上库失败");
        let mut buf = Vec::new();
        flow(&db, &[], &mut buf).await.expect("只读 dry-run 不该失败");
        let text = String::from_utf8(buf).expect("UTF-8");
        println!("{text}");
        assert!(text.contains("引用改写清单"), "{text}");
        assert!(text.contains("本工具只出计划"), "{text}");
    }

    #[tokio::test]
    async fn flow_rejects_unknown_and_incomplete_args() {
        let client = client().await;
        assert!(run(&client, &["json"]).await.contains("用法：dups json"));
        assert!(run(&client, &["nope"]).await.contains("未知参数"));
        assert!(run(&client, &["all"]).await.contains("重复组 0"));
    }
}
