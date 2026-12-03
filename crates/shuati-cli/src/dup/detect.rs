//! 重复题检测：`dup_candidates` 图的连通分量、合并计划、5 张引用表的影响面。
//!
//! 只读：全是 `SELECT`，一行数据都不改；分组与并账都在内存里算。
//! 分组的定义、keeper 三条规则、5 类引用为什么要改写的来龙去脉见父模块文档。

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use serde::Serialize;
use shuati_core::model::Source;
use surrealdb::engine::any::Any;
use surrealdb::types::{RecordId, SurrealValue};
use surrealdb::Surreal;

use crate::db;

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
pub(super) const SQL_LOAD: &str = "SELECT id, sources, weight, tags, dup_candidates FROM question \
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
pub(super) struct QuestionRow {
    pub(super) id: RecordId,
    pub(super) sources: Vec<Source>,
    pub(super) weight: i64,
    pub(super) tags: Vec<String>,
    pub(super) dup_candidates: Vec<RecordId>,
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
pub(super) struct RefSnapshot {
    pub(super) attempt: Vec<RecordId>,
    pub(super) review_item: Vec<RecordId>,
    pub(super) note: Vec<RecordId>,
    pub(super) practice_session: Vec<Vec<RecordId>>,
    pub(super) exam_paper: Vec<Vec<RecordId>>,
}

/// 一张表的影响面。`rows` = 需要改写的**行**数（只数指向 drop 的）；
/// `per_group[i]` = 第 i 组命中的行数。同一行若同时含两组的 drop，两组各计一次，
/// 所以 `per_group` 之和可能大于 `rows`。
#[derive(Debug, Clone, Serialize)]
pub(super) struct TableHits {
    pub(super) table: &'static str,
    pub(super) rows: i64,
    pub(super) per_group: Vec<i64>,
}

/// 唯一索引冲突：同一组里 keep 与这些 drop 在 `review_item` / `note` 上都有行。
#[derive(Debug, Clone, Serialize)]
pub(super) struct ConflictEntry {
    pub(super) keep: String,
    pub(super) review_item: Vec<String>,
    pub(super) note: Vec<String>,
}

/// sources 序列化成 `year|region|paper|seq`，便于去重与断言。
pub(super) fn source_key(source: &Source) -> String {
    format!(
        "{}|{}|{}|{}",
        source.year, source.region, source.paper, source.seq
    )
}

/// `question:xxx` → (组下标, 是否 drop)。keep 也进表：唯一索引冲突要判断「keep 是否已有行」。
///
/// 键用 `db::rid_key` 的字符串形态而不是 `RecordId`：`RecordId` 内部带可变容器，
/// 不适合直接做哈希键（clippy 的 `mutable_key_type`），字符串既稳又便宜。
pub(super) fn build_lookup(groups: &[Candidate]) -> HashMap<String, (usize, bool)> {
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
pub(super) async fn read_refs(client: &Surreal<Any>, ids: &[RecordId]) -> Result<RefSnapshot> {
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
pub(super) fn count_scalar(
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
pub(super) fn count_array(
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
pub(super) fn find_conflicts(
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

// ---------------------------------------------------------------- 测试（纯逻辑）

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, sources: &[&str], weight: i64, tags: &[&str], cands: &[&str]) -> DupRow {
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
        assert_eq!(
            a.merged_sources.len(),
            3,
            "三份来源去重保序: {:?}",
            a.merged_sources
        );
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
}
