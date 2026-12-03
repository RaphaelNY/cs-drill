//! `paper` 的单测：从 `paper.rs` 的 `mod tests` 整块搬出（仅去掉模块缩进），测试体未改。
//!
//! 这里用 `super::` 访问父模块的共享纯逻辑与四个子模块的私有项
//! （`paper::tests` 是 `paper` 的后代，`pub(super)` 对它可见）。

use super::generate::*;
use super::list::*;
use super::report::*;
use super::session::*;
use super::*;
use crate::db::{rid_key, Db};
use shuati_core::model::{QuestionOption, Source};
use std::collections::BTreeMap;
use surrealdb::types::{Datetime, RecordId, SurrealValue};

fn q(id: &str) -> RecordId {
    RecordId::new("question", id)
}

fn source(year: i64, region: &str, paper: &str, seq: i64) -> Source {
    Source {
        year,
        region: region.to_string(),
        paper: paper.to_string(),
        seq,
    }
}

#[test]
fn fnv1a64_matches_reference_vectors() {
    // FNV-1a 64 的公开参考向量（空串、单字节 "a"、"abc"）
    assert_eq!(fnv1a64_hex(""), "cbf29ce484222325");
    assert_eq!(fnv1a64_hex("a"), "af63dc4c8601ec8c");
    assert_eq!(fnv1a64_hex("abc"), "e71fa2190541574b");
    assert_eq!(fnv1a64_hex("hello world"), "779a65e7023cd2e7");
    let hex = fnv1a64_hex("hello world");
    assert_eq!(hex.len(), 16);
    assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
    assert!(!hex.chars().any(|c| c.is_ascii_uppercase()));
}

fn spec(questions: &[&str]) -> PaperSpec {
    PaperSpec {
        title: "2023年重庆市选调《行测》题".into(),
        year: 2023,
        region: "选调".into(),
        modules: vec!["常识判断".into()],
        questions: questions.iter().map(|s| s.to_string()).collect(),
        seqs: (0..questions.len()).map(|i| i as i64 + 1).collect(),
    }
}

#[test]
fn content_hash_is_stable_and_order_sensitive() {
    let a = spec(&["question:q1", "question:q2"]);
    let b = spec(&["question:q1", "question:q2"]);
    assert_eq!(content_hash(&a), content_hash(&b), "同输入必须同值");
    assert_eq!(
        content_hash(&a),
        fnv1a64_hex("2023|选调|2023年重庆市选调《行测》题|question:q1,question:q2")
    );
    // 题序变化 → 不同指纹
    let swapped = spec(&["question:q2", "question:q1"]);
    assert_ne!(content_hash(&a), content_hash(&swapped));
    // 题目集合变化 → 不同指纹
    assert_ne!(content_hash(&a), content_hash(&spec(&["question:q1"])));
    // 年份 / 地区变化 → 不同指纹
    let mut other = spec(&["question:q1", "question:q2"]);
    other.year = 2022;
    assert_ne!(content_hash(&a), content_hash(&other));
    other.year = 2023;
    other.region = "国考".into();
    assert_ne!(content_hash(&a), content_hash(&other));
}

#[test]
fn order_questions_sorts_by_seq_then_key_and_dedupes() {
    let items = vec![
        (3, "question:c".to_string()),
        (1, "question:b".to_string()),
        (1, "question:a".to_string()),
        (2, "question:a".to_string()),
        (1, "question:b".to_string()), // 重复项，只保留一次
    ];
    assert_eq!(
        order_questions(&items),
        vec![
            "question:a".to_string(), // seq=1，key 字典序在 b 前
            "question:b".to_string(),
            "question:c".to_string(),
        ]
    );
    assert!(order_questions(&[]).is_empty());
}

#[test]
fn duration_min_clamps_at_both_ends() {
    assert_eq!(duration_min(0), 60);
    assert_eq!(duration_min(1), 60);
    assert_eq!(duration_min(65), 60); // round(60) = 60
    assert_eq!(duration_min(130), 120);
    assert_eq!(duration_min(999), 180);
    assert_eq!(duration_min(-5), 60);
}

#[test]
fn fmt_clock_covers_minutes_and_hours() {
    assert_eq!(fmt_clock(59), "0:59");
    assert_eq!(fmt_clock(754), "12:34");
    assert_eq!(fmt_clock(3723), "1:02:03");
    assert_eq!(fmt_clock(0), "0:00");
    assert_eq!(fmt_clock(-3), "0:00");
}

#[test]
fn thousands_groups_digits() {
    assert_eq!(thousands(0), "0");
    assert_eq!(thousands(515), "515");
    assert_eq!(thousands(28665), "28,665");
    assert_eq!(thousands(8477), "8,477");
    assert_eq!(thousands(1234567), "1,234,567");
}

#[test]
fn preview_chars_keeps_chinese_intact() {
    assert_eq!(preview_chars("短卷名", 40), "短卷名");
    assert_eq!(preview_chars("一二三四五六", 4), "一二三四…");
    assert_eq!(preview_chars("  留白  ", 10), "留白");
}

#[test]
fn pace_note_compares_against_suggestion() {
    assert_eq!(pace_note(120, 60 * 60 * 1000), "比建议时长快 60 分钟");
    assert_eq!(pace_note(120, 60 * 120 * 1000), "与建议时长持平");
    assert_eq!(pace_note(120, 60 * 125 * 1000), "比建议时长慢 5 分钟");
}

#[test]
fn aggregate_groups_by_paper_and_keeps_first_module_order() {
    let rows = vec![
        QuestionRow {
            id: q("a"),
            module: "常识判断".into(),
            sources: vec![source(2023, "选调", "卷A", 2)],
        },
        QuestionRow {
            id: q("b"),
            module: "数量关系".into(),
            sources: vec![source(2023, "选调", "卷A", 1), source(2022, "国考", "卷B", 1)],
        },
        QuestionRow {
            id: q("c"),
            module: "数量关系".into(),
            sources: vec![source(2023, "选调", "卷A", 2)],
        },
    ];
    let specs = aggregate(&rows);
    assert_eq!(specs.len(), 2);
    // BTreeMap 先按 (year, region, title) 排序：2022 卷在前
    assert_eq!(specs[0].title, "卷B");
    assert_eq!(specs[0].questions, vec!["question:b".to_string()]);
    assert_eq!(specs[0].modules, vec!["数量关系"]);
    assert_eq!(specs[1].title, "卷A");
    // seq=2 的两题按 key 字典序；同题（b）在卷A里只有一条
    assert_eq!(
        specs[1].questions,
        vec![
            "question:b".to_string(),
            "question:a".to_string(),
            "question:c".to_string()
        ]
    );
    assert_eq!(specs[1].seqs, vec![1, 2, 2]);
    // 首次出现顺序：a 的模块先出现
    assert_eq!(specs[1].modules, vec!["常识判断", "数量关系"]);
}

#[test]
fn tally_keeps_last_answer_per_question() {
    let attempts = vec![
        AttemptRow {
            question: q("a"),
            correct: false,
        },
        AttemptRow {
            question: q("b"),
            correct: true,
        },
        AttemptRow {
            question: q("a"),
            correct: true,
        },
    ];
    let (answered, correct, per_question) = tally(&attempts);
    assert_eq!(answered, 2);
    assert_eq!(correct, 2);
    assert_eq!(per_question.get("question:a"), Some(&true));
    let empty = tally(&[]);
    assert_eq!((empty.0, empty.1), (0, 0));
    assert!(empty.2.is_empty());
}

#[test]
fn module_report_counts_all_questions_and_skips_missing_modules() {
    let questions = vec![q("a"), q("b"), q("c"), q("gone")];
    let modules: BTreeMap<String, String> = [
        ("question:a".to_string(), "常识判断".to_string()),
        ("question:b".to_string(), "数量关系".to_string()),
        ("question:c".to_string(), "数量关系".to_string()),
    ]
    .into_iter()
    .collect();
    let per_question: BTreeMap<String, bool> = [
        ("question:a".to_string(), true),
        ("question:b".to_string(), false),
    ]
    .into_iter()
    .collect();
    let report = module_report(&questions, &modules, &per_question);
    assert_eq!(report.len(), 2);
    assert_eq!(report[0].0, "常识判断");
    assert_eq!(
        report[0].1,
        ModuleStat {
            total: 1,
            answered: 1,
            correct: 1
        }
    );
    assert_eq!(report[1].0, "数量关系");
    assert_eq!(
        report[1].1,
        ModuleStat {
            total: 2,
            answered: 1,
            correct: 0
        }
    );
}

// ---------- 端到端：临时嵌入库（surrealkv 文件），不碰线上 ----------

const TEST_SCHEMA: &str = r#"
-- 与线上 v1 schema 同构（内容取不到差异即可，细节按 INFO FOR TABLE question 抄）
DEFINE TABLE IF NOT EXISTS question SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS module            ON question TYPE string;
DEFINE FIELD IF NOT EXISTS qtype             ON question TYPE string;
DEFINE FIELD IF NOT EXISTS stem              ON question TYPE string;
DEFINE FIELD IF NOT EXISTS options           ON question TYPE array<object>;
DEFINE FIELD IF NOT EXISTS options.*         ON question TYPE object;
DEFINE FIELD IF NOT EXISTS options.*.key     ON question TYPE string;
DEFINE FIELD IF NOT EXISTS options.*.text    ON question TYPE string;
DEFINE FIELD IF NOT EXISTS answer            ON question TYPE array<string>;
DEFINE FIELD IF NOT EXISTS answer.*          ON question TYPE string;
DEFINE FIELD IF NOT EXISTS explanation       ON question TYPE none | string;
DEFINE FIELD IF NOT EXISTS sources           ON question TYPE array<object>;
DEFINE FIELD IF NOT EXISTS sources.*         ON question TYPE object;
DEFINE FIELD IF NOT EXISTS sources.*.paper   ON question TYPE string;
DEFINE FIELD IF NOT EXISTS sources.*.region  ON question TYPE string;
DEFINE FIELD IF NOT EXISTS sources.*.seq     ON question TYPE int;
DEFINE FIELD IF NOT EXISTS sources.*.year    ON question TYPE int;
DEFINE FIELD IF NOT EXISTS weight            ON question TYPE int;
DEFINE FIELD IF NOT EXISTS tags              ON question TYPE array<string>;
DEFINE FIELD IF NOT EXISTS tags.*            ON question TYPE string;
DEFINE FIELD IF NOT EXISTS images            ON question TYPE array<string>;
DEFINE FIELD IF NOT EXISTS images.*          ON question TYPE string;
DEFINE FIELD IF NOT EXISTS hash              ON question TYPE string;
DEFINE FIELD IF NOT EXISTS dup_candidates    ON question TYPE array;
DEFINE FIELD IF NOT EXISTS qid               ON question TYPE none | int;
DEFINE FIELD IF NOT EXISTS material_id       ON question TYPE none | int;

DEFINE TABLE IF NOT EXISTS exam_paper SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS title          ON exam_paper TYPE string;
DEFINE FIELD IF NOT EXISTS year           ON exam_paper TYPE int;
DEFINE FIELD IF NOT EXISTS region         ON exam_paper TYPE string;
DEFINE FIELD IF NOT EXISTS module         ON exam_paper TYPE option<string>;
DEFINE FIELD IF NOT EXISTS modules        ON exam_paper TYPE array<string>;
DEFINE FIELD IF NOT EXISTS origin         ON exam_paper TYPE option<string>;
DEFINE FIELD IF NOT EXISTS content_hash   ON exam_paper TYPE string;
DEFINE FIELD IF NOT EXISTS question_count ON exam_paper TYPE int;
DEFINE FIELD IF NOT EXISTS duration_min   ON exam_paper TYPE option<int>;
DEFINE FIELD IF NOT EXISTS questions      ON exam_paper TYPE array<record<question>>;
DEFINE FIELD IF NOT EXISTS created_at     ON exam_paper TYPE datetime;
DEFINE FIELD IF NOT EXISTS updated_at     ON exam_paper TYPE datetime;
DEFINE INDEX IF NOT EXISTS idx_exam_paper_hash ON exam_paper FIELDS content_hash UNIQUE;

DEFINE TABLE IF NOT EXISTS practice_session SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS owner          ON practice_session TYPE option<record<user>>;
DEFINE FIELD IF NOT EXISTS mode           ON practice_session TYPE string;
DEFINE FIELD IF NOT EXISTS status         ON practice_session TYPE string;
DEFINE FIELD IF NOT EXISTS title          ON practice_session TYPE option<string>;
DEFINE FIELD IF NOT EXISTS module         ON practice_session TYPE option<string>;
DEFINE FIELD IF NOT EXISTS paper          ON practice_session TYPE option<record<exam_paper>>;
DEFINE FIELD IF NOT EXISTS order_mode     ON practice_session TYPE string;
DEFINE FIELD IF NOT EXISTS weighted       ON practice_session TYPE bool;
DEFINE FIELD IF NOT EXISTS question_count ON practice_session TYPE int;
DEFINE FIELD IF NOT EXISTS questions      ON practice_session TYPE array<record<question>>;
DEFINE FIELD IF NOT EXISTS cursor         ON practice_session TYPE int;
DEFINE FIELD IF NOT EXISTS answered_count ON practice_session TYPE int;
DEFINE FIELD IF NOT EXISTS correct_count  ON practice_session TYPE int;
DEFINE FIELD IF NOT EXISTS started_at     ON practice_session TYPE datetime;
DEFINE FIELD IF NOT EXISTS finished_at    ON practice_session TYPE option<datetime>;
DEFINE FIELD IF NOT EXISTS elapsed_ms     ON practice_session TYPE int;
DEFINE FIELD IF NOT EXISTS device_id      ON practice_session TYPE option<string>;
DEFINE FIELD IF NOT EXISTS created_at     ON practice_session TYPE datetime;
DEFINE FIELD IF NOT EXISTS updated_at     ON practice_session TYPE datetime;

DEFINE TABLE IF NOT EXISTS attempt SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS owner          ON attempt TYPE option<record<user>>;
DEFINE FIELD IF NOT EXISTS question     ON attempt TYPE record<question>;
DEFINE FIELD IF NOT EXISTS session      ON attempt TYPE option<record<practice_session>>;
DEFINE FIELD IF NOT EXISTS paper        ON attempt TYPE option<record<exam_paper>>;
DEFINE FIELD IF NOT EXISTS mode         ON attempt TYPE string;
DEFINE FIELD IF NOT EXISTS seq          ON attempt TYPE option<int>;
DEFINE FIELD IF NOT EXISTS chosen       ON attempt TYPE array<string>;
DEFINE FIELD IF NOT EXISTS correct      ON attempt TYPE bool;
DEFINE FIELD IF NOT EXISTS elapsed_ms   ON attempt TYPE int;
DEFINE FIELD IF NOT EXISTS review_grade ON attempt TYPE option<string>;
DEFINE FIELD IF NOT EXISTS answered_at  ON attempt TYPE datetime;
DEFINE FIELD IF NOT EXISTS device_id    ON attempt TYPE option<string>;
DEFINE FIELD IF NOT EXISTS created_at   ON attempt TYPE datetime;
DEFINE FIELD IF NOT EXISTS updated_at   ON attempt TYPE datetime;

DEFINE TABLE IF NOT EXISTS review_item SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS question         ON review_item TYPE record<question>;
DEFINE FIELD IF NOT EXISTS state            ON review_item TYPE string;
DEFINE FIELD IF NOT EXISTS ease             ON review_item TYPE float;
DEFINE FIELD IF NOT EXISTS interval_days    ON review_item TYPE float;
DEFINE FIELD IF NOT EXISTS repetitions      ON review_item TYPE int;
DEFINE FIELD IF NOT EXISTS lapses           ON review_item TYPE int;
DEFINE FIELD IF NOT EXISTS due_at           ON review_item TYPE datetime;
DEFINE FIELD IF NOT EXISTS last_reviewed_at ON review_item TYPE option<datetime>;
DEFINE FIELD IF NOT EXISTS last_result      ON review_item TYPE option<string>;
DEFINE FIELD IF NOT EXISTS wrong_count      ON review_item TYPE int;
DEFINE FIELD IF NOT EXISTS device_id        ON review_item TYPE option<string>;
DEFINE FIELD IF NOT EXISTS created_at       ON review_item TYPE datetime;
DEFINE FIELD IF NOT EXISTS updated_at       ON review_item TYPE datetime;
DEFINE INDEX IF NOT EXISTS idx_review_item_question ON review_item FIELDS question UNIQUE;
"#;

/// 建一个临时嵌入库：先用未认证连接（嵌入库默认 owner）写 root 用户，
/// 再按线上同款凭据用 `Db::connect` 重连并建 schema。全程不碰线上库。
async fn test_db(tag: &str) -> (Db, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "shuati-paper-test-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let url = format!("surrealkv://{}", dir.display());
    {
        let boot = surrealdb::engine::any::connect(&url)
            .await
            .expect("打开临时嵌入库失败");
        boot.use_ns("shuati").use_db("main").await.expect("选库失败");
        boot.query("DEFINE USER root ON ROOT PASSWORD 'testpw' ROLES OWNER;")
            .await
            .expect("写 root 用户失败")
            .check()
            .expect("写 root 用户失败");
    }
    // bootstrap 连接关闭后引擎异步关库，重连要等 LOCK 释放。
    let mut connected = None;
    for _ in 0..60 {
        match crate::db::connect(&url, "shuati", "main", "root", "testpw", crate::config::AuthMode::Root, "account").await {
            Ok(db) => {
                connected = Some(db);
                break;
            }
            Err(_) => {
                for _ in 0..20 {
                    tokio::task::yield_now().await;
                }
            }
        }
    }
    let db = connected.expect("连接临时嵌入库失败");
    db.client()
        .query(TEST_SCHEMA)
        .await
        .expect("建 schema 失败")
        .check()
        .expect("建 schema 失败");
    (db, dir)
}

#[derive(Debug, SurrealValue)]
struct SeedQuestion {
    module: String,
    qtype: String,
    stem: String,
    options: Vec<QuestionOption>,
    answer: Vec<String>,
    explanation: Option<String>,
    sources: Vec<Source>,
    weight: i64,
    tags: Vec<String>,
    images: Vec<String>,
    hash: String,
    dup_candidates: Vec<RecordId>,
    qid: Option<i64>,
    material_id: Option<i64>,
}

async fn seed(db: &Db, key: &str, module: &str, sources: Vec<Source>) -> RecordId {
    let question = SeedQuestion {
        module: module.to_string(),
        qtype: "single".into(),
        stem: format!("题干-{key}"),
        options: vec![
            QuestionOption {
                key: "A".into(),
                text: "甲".into(),
            },
            QuestionOption {
                key: "B".into(),
                text: "乙".into(),
            },
        ],
        answer: vec!["A".into()],
        explanation: Some("解析".into()),
        sources,
        weight: 1,
        tags: vec![],
        images: vec![],
        hash: format!("hash-{key}"),
        dup_candidates: vec![],
        qid: None,
        material_id: None,
    };
    let created: Option<RecordId> = db
        .client()
        .query("CREATE type::record('question', $k) CONTENT $q")
        .bind(("k", key.to_string()))
        .bind(("q", question))
        .await
        .expect("写题目失败")
        .take(0)
        .expect("写题目失败");
    created.expect("写题目失败：无 id")
}

#[derive(Debug, SurrealValue)]
struct PaperCheck {
    id: RecordId,
    title: String,
    year: i64,
    region: String,
    module: Option<String>,
    modules: Vec<String>,
    origin: Option<String>,
    content_hash: String,
    question_count: i64,
    duration_min: Option<i64>,
    questions: Vec<RecordId>,
}

#[derive(Debug, SurrealValue)]
struct SessionCheck {
    id: RecordId,
    mode: String,
    status: String,
    title: Option<String>,
    paper: Option<RecordId>,
    module: Option<String>,
    order_mode: String,
    weighted: bool,
    question_count: i64,
    questions: Vec<RecordId>,
    cursor: i64,
    answered_count: i64,
    correct_count: i64,
    finished_at: Option<Datetime>,
    device_id: Option<String>,
}

#[derive(Debug, SurrealValue)]
struct AttemptCheck {
    question: RecordId,
    session: Option<RecordId>,
    paper: Option<RecordId>,
    mode: String,
    seq: Option<i64>,
    chosen: Vec<String>,
    correct: bool,
    review_grade: Option<String>,
}

async fn session_of(db: &Db, id: &RecordId) -> SessionCheck {
    db.client()
        .select::<Option<SessionCheck>>(id.clone())
        .await
        .expect("读会话失败")
        .expect("会话不存在")
}

async fn attempts_of(db: &Db, id: &RecordId) -> Vec<AttemptCheck> {
    db.client()
        .query(
            "SELECT question, session, paper, mode, seq, chosen, correct, review_grade \
             FROM attempt WHERE session = $s ORDER BY seq",
        )
        .bind(("s", id.clone()))
        .await
        .expect("读 attempt 失败")
        .take(0)
        .expect("读 attempt 失败")
}

#[tokio::test]
async fn generate_list_and_answer_flows_against_embedded_db() {
    let (db, dir) = test_db("flow").await;
    let device = "test-device";

    let q1 = seed(&db, "q1", "常识判断", vec![source(2023, "选调", "卷A《行测》题", 1)]).await;
    let q2 = seed(&db, "q2", "数量关系", vec![source(2023, "选调", "卷A《行测》题", 2)]).await;
    let q3 = seed(
        &db,
        "q3",
        "数量关系",
        vec![
            source(2023, "选调", "卷A《行测》题", 3),
            source(2022, "国考", "卷B《行测》题", 1),
        ],
    )
    .await;
    let q4 = seed(&db, "q4", "常识判断", vec![source(2023, "选调", "卷A《行测》题", 4)]).await;
    let q5 = seed(&db, "q5", "言语理解", vec![source(2022, "国考", "卷B《行测》题", 2)]).await;

    // ---- papers build ----
    let mut out = Vec::new();
    generate_flow(&db, &[], &mut out).await.expect("generate 失败");
    let text = String::from_utf8(out).expect("输出不是 UTF-8");
    assert!(text.contains("已生成/更新 2 份卷"), "{text}");
    assert!(text.contains("含 6 条题目引用"), "{text}");
    assert!(text.contains("共 1 题有多个来源"), "{text}");
    assert!(text.contains("2023 年：1 卷"), "{text}");
    assert!(text.contains("2022 年：1 卷"), "{text}");
    assert!(text.contains("提示：输入 papers 查看列表"), "{text}");

    let papers: Vec<PaperCheck> = db
        .client()
        .query("SELECT * FROM exam_paper ORDER BY year DESC")
        .await
        .expect("读卷失败")
        .take(0)
        .expect("读卷失败");
    assert_eq!(papers.len(), 2);
    let paper_a = &papers[0];
    assert_eq!(paper_a.title, "卷A《行测》题");
    assert_eq!(paper_a.year, 2023);
    assert_eq!(paper_a.region, "选调");
    assert_eq!(paper_a.module, None, "整卷的 module 必须是 NONE 而不是空串");
    assert_eq!(paper_a.modules, vec!["常识判断", "数量关系"]);
    assert_eq!(paper_a.origin.as_deref(), Some(ORIGIN));
    assert_eq!(paper_a.question_count, 4);
    assert_eq!(paper_a.duration_min, Some(60));
    assert_eq!(
        paper_a.questions,
        vec![q1.clone(), q2, q3.clone(), q4.clone()]
    );
    let expected_hash = fnv1a64_hex(&format!(
        "2023|选调|卷A《行测》题|{}",
        ["q1", "q2", "q3", "q4"]
            .iter()
            .map(|k| format!("question:{k}"))
            .collect::<Vec<_>>()
            .join(",")
    ));
    assert_eq!(paper_a.content_hash, expected_hash);
    assert_eq!(
        rid_key(&paper_a.id),
        format!("exam_paper:{expected_hash}"),
        "记录 id 必须由 content_hash 派生"
    );
    assert_eq!(papers[1].title, "卷B《行测》题");
    assert_eq!(papers[1].questions, vec![q3, q5]);

    // 幂等：再跑一次不新增
    let mut out = Vec::new();
    generate_flow(&db, &[], &mut out)
        .await
        .expect("重复 generate 失败");
    let text = String::from_utf8(out).expect("输出不是 UTF-8");
    assert!(text.contains("幂等"), "{text}");
    let count = count_papers(&db).await.expect("计数失败");
    assert_eq!(count, 2, "重复 build 必须幂等");

    // ---- papers 列表 ----
    let mut out = Vec::new();
    list_flow(&db, &[], &mut out).await.expect("list 失败");
    let text = String::from_utf8(out).expect("输出不是 UTF-8");
    assert!(text.contains("共 2 份卷"), "{text}");
    assert!(
        text.contains("  1. 2023 年·选调·4 题·2 模块·建议 60 分钟  卷A《行测》题"),
        "{text}"
    );
    assert!(
        text.contains("  2. 2022 年·国考·2 题·2 模块·建议 60 分钟  卷B《行测》题"),
        "{text}"
    );

    let mut out = Vec::new();
    list_flow(&db, &["国考".to_string()], &mut out)
        .await
        .expect("关键词过滤失败");
    let text = String::from_utf8(out).expect("输出不是 UTF-8");
    assert!(text.contains("共 1 份卷匹配“国考”"), "{text}");
    // 序号用全表序号：过滤后第 1 行仍然是"2."，与 paper 2 对得上
    assert!(
        text.contains("  2. 2022 年·国考·2 题·2 模块·建议 60 分钟  卷B《行测》题"),
        "{text}"
    );
    assert!(!text.contains("2023 年·选调"), "{text}");

    let mut out = Vec::new();
    list_flow(&db, &["不存在".to_string()], &mut out)
        .await
        .expect("空过滤失败");
    assert_eq!(
        String::from_utf8(out).expect("输出不是 UTF-8"),
        "没有匹配的卷。先运行 papers build 从题库生成套卷。\n"
    );

    // ---- paper 选择：序号越界 / 关键词不唯一 ----
    let mut no_input = std::io::empty();
    let mut out = Vec::new();
    start_flow(&db, device, &["99".to_string()], &mut no_input, &mut out)
        .await
        .expect("越界序号失败");
    assert!(String::from_utf8(out).unwrap().contains("没有第 99 份卷"));

    let mut out = Vec::new();
    start_flow(&db, device, &["行测".to_string()], &mut no_input, &mut out)
        .await
        .expect("多命中失败");
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("匹配到 2 份卷"), "{text}");

    // ---- paper 1：答错一题 → 跳过一题 → q 退出 ----
    let mut input = std::io::Cursor::new(b"b\ns\nq\n".to_vec());
    let mut out = Vec::new();
    start_flow(&db, device, &["1".to_string()], &mut input, &mut out)
        .await
        .expect("开卷失败");
    let text = String::from_utf8(out).expect("输出不是 UTF-8");
    assert!(
        text.contains("开始套卷：卷A《行测》题 · 4 题 · 建议 60 分钟"),
        "{text}"
    );
    assert!(
        text.contains("第 1/4 题 · 已用 0:00 / 建议 60 分钟"),
        "{text}"
    );
    assert!(
        text.contains("✗ 错误 你选 B. 乙，正确 A. 甲"),
        "{text}"
    );
    assert!(text.contains("已保存进度（第 2/4 题）"), "{text}");

    let sessions: Vec<SessionCheck> = db
        .client()
        .query("SELECT * FROM practice_session")
        .await
        .expect("读会话失败")
        .take(0)
        .expect("读会话失败");
    assert_eq!(sessions.len(), 1);
    let session = &sessions[0];
    assert_eq!(session.mode, "paper");
    assert_eq!(session.status, "active");
    assert_eq!(session.order_mode, "sequential");
    assert!(!session.weighted);
    assert_eq!(session.module, None);
    assert_eq!(session.title.as_deref(), Some("卷A《行测》题"));
    assert_eq!(
        session.paper.as_ref().map(rid_key),
        Some(rid_key(&paper_a.id))
    );
    assert_eq!(session.questions, paper_a.questions);
    assert_eq!(session.question_count, 4);
    assert_eq!(session.cursor, 2);
    assert_eq!(session.answered_count, 1);
    assert_eq!(session.correct_count, 0);
    assert_eq!(session.device_id.as_deref(), Some(device));
    assert!(session.finished_at.is_none(), "q 退出后会话必须保持 active");

    let attempts = attempts_of(&db, &session.id).await;
    assert_eq!(attempts.len(), 1, "跳过的题不写 attempt");
    assert_eq!(attempts[0].mode, "paper");
    assert_eq!(attempts[0].seq, Some(1));
    assert_eq!(attempts[0].chosen, vec!["B".to_string()]);
    assert!(!attempts[0].correct);
    assert_eq!(attempts[0].review_grade, None);
    assert_eq!(
        attempts[0].session.as_ref().map(rid_key),
        Some(rid_key(&session.id))
    );
    assert_eq!(
        attempts[0].paper.as_ref().map(rid_key),
        Some(rid_key(&paper_a.id))
    );
    assert_eq!(rid_key(&attempts[0].question), rid_key(&q1));

    // 答错进复习调度
    assert_eq!(
        count_papers_of(&db, "review_item").await,
        1,
        "答错应该进复习调度"
    );

    // ---- resume：列出 ----
    let mut out = Vec::new();
    resume_flow(&db, device, &[], &mut no_input, &mut out)
        .await
        .expect("resume 列表失败");
    let text = String::from_utf8(out).expect("输出不是 UTF-8");
    assert!(text.contains("可续的套卷会话（1 个）"), "{text}");
    assert!(text.contains("卷A《行测》题（4 题）"), "{text}");
    assert!(text.contains("进度 2/4"), "{text}");
    assert!(text.contains("开始于"), "{text}");

    // ---- resume 1：接着答完剩下两题 ----
    let mut input = std::io::Cursor::new(b"a\na\n".to_vec());
    let mut out = Vec::new();
    resume_flow(&db, device, &["1".to_string()], &mut input, &mut out)
        .await
        .expect("续刷失败");
    let text = String::from_utf8(out).expect("输出不是 UTF-8");
    assert!(text.contains("继续套卷：卷A《行测》题 · 从第 3 题开始"), "{text}");
    assert!(text.contains("交卷报告 · 卷A《行测》题"), "{text}");
    assert!(text.contains("常识判断"), "{text}");
    assert!(text.contains("数量关系"), "{text}");
    assert!(text.contains("总计"), "{text}");
    assert!(text.contains("比建议时长快 60 分钟"), "{text}");
    // 最弱模块（判断推理/政治理论 25%）应给出一条可照抄的下一步
    assert!(text.contains("薄弱模块"), "{text}");
    assert!(text.contains("--wrong"), "{text}");
    // 交卷后应带一份错题复盘（不含"全对"的卷）
    assert!(text.contains("错题复盘"), "{text}");
    assert!(text.contains("你选 "), "{text}");
    assert!(text.contains("正确 "), "{text}");

    // papers review <序号>：同一份复盘可以随时回看
    let mut out = Vec::new();
    let mut review_input = std::io::Cursor::new(Vec::new());
    review_flow(&db, device, &["1".to_string()], &mut review_input, &mut out)
        .await
        .expect("复盘失败");
    let review = String::from_utf8(out).expect("输出不是 UTF-8");
    assert!(review.contains("最近一次交卷"), "{review}");
    assert!(review.contains("错题复盘"), "{review}");
    assert!(review.contains("#"), "应带卷内题号：{review}");
    // 回车（EOF）不该误开重练
    assert!(!review.contains("练习完成"), "{review}");

    // 复盘里输入一个错题题号 → 直接对这道题开单题重练
    let seq = review
        .split('#')
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .expect("复盘应带 #题号")
        .to_string();
    let mut out = Vec::new();
    let mut redrill_input =
        std::io::Cursor::new(format!("{seq}\na\n").into_bytes());
    review_flow(&db, device, &["1".to_string()], &mut redrill_input, &mut out)
        .await
        .expect("重练失败");
    let redrill = String::from_utf8(out).expect("输出不是 UTF-8");
    assert!(redrill.contains("重练"), "{redrill}");
    assert!(redrill.contains(&format!("#{seq}")), "标题应带题号：{redrill}");
    assert!(redrill.contains("练习完成"), "{redrill}");
    // 重练本身也有一条会话（单题），与交卷那场分开
    #[derive(Debug, surrealdb::types::SurrealValue)]
    struct CountRow {
        n: i64,
    }
    let rows: Vec<CountRow> = db
        .client()
        .query("SELECT count() AS n FROM practice_session GROUP ALL")
        .await
        .expect("读会话数")
        .take(0)
        .expect("解析会话数");
    let n = rows.first().map(|r| r.n).unwrap_or(0);
    assert!(n >= 2, "复盘重练应新建会话，实际 {n}");

    // 输入 all → 整卷错题开一场（这卷只有 1 道错题，所以是一场 1 题会话）
    let mut out = Vec::new();
    let mut all_input = std::io::Cursor::new(b"all\na\n".to_vec());
    review_flow(&db, device, &["1".to_string()], &mut all_input, &mut out)
        .await
        .expect("整卷重练失败");
    let all_out = String::from_utf8(out).expect("输出不是 UTF-8");
    assert!(all_out.contains("全部错题"), "(all_out)");
    assert!(all_out.contains("练习完成"), "{all_out}");

    let session_after = session_of(&db, &session.id).await;
    assert_eq!(session_after.status, "finished");
    assert!(session_after.finished_at.is_some());
    assert_eq!(session_after.cursor, 4);
    assert_eq!(session_after.answered_count, 3, "q1 错 + q3/q4 对，q2 跳过");
    assert_eq!(session_after.correct_count, 2);
    let attempts = attempts_of(&db, &session_after.id).await;
    assert_eq!(attempts.len(), 3);
    assert_eq!(attempts[1].seq, Some(3));
    assert_eq!(attempts[2].seq, Some(4));

    // 答对不进复习调度：review_item 仍是 1 条
    assert_eq!(count_papers_of(&db, "review_item").await, 1);

    // ---- 放弃：新开一卷，立即 q，然后 resume <序号> drop ----
    let mut input = std::io::Cursor::new(b"q\n".to_vec());
    let mut out = Vec::new();
    start_flow(&db, device, &["卷B".to_string()], &mut input, &mut out)
        .await
        .expect("开第二卷失败");
    assert!(String::from_utf8(out)
        .unwrap()
        .contains("已保存进度（第 0/2 题）"));

    // 混一个练习会话，验证 resume 列表会跳过它
    db.client()
        .query(
            "CREATE practice_session CONTENT {
                mode: 'practice', status: 'active', module: '常识判断',
                order_mode: 'random', weighted: true, question_count: 1,
                questions: $qs, cursor: 0, answered_count: 0, correct_count: 0,
                started_at: time::now(), elapsed_ms: 0, device_id: $d,
                created_at: time::now(), updated_at: time::now()
             }",
        )
        .bind(("qs", vec![q1.clone()]))
        .bind(("d", device.to_string()))
        .await
        .expect("写练习会话失败")
        .check()
        .expect("写练习会话失败");

    let mut out = Vec::new();
    resume_flow(&db, device, &[], &mut no_input, &mut out)
        .await
        .expect("resume 列表失败");
    let text = String::from_utf8(out).expect("输出不是 UTF-8");
    assert!(text.contains("可续的套卷会话（1 个）"), "{text}");
    assert!(
        text.contains("（另有 1 个未完成的练习 / 复习会话，不支持续刷）"),
        "{text}"
    );

    let mut out = Vec::new();
    resume_flow(
        &db,
        device,
        &["1".to_string(), "drop".to_string()],
        &mut no_input,
        &mut out,
    )
    .await
    .expect("放弃失败");
    assert!(String::from_utf8(out)
        .unwrap()
        .contains("已放弃会话：卷B《行测》题"));

    let abandoned: Vec<SessionCheck> = db
        .client()
        .query("SELECT * FROM practice_session WHERE status = 'abandoned'")
        .await
        .expect("读会话失败")
        .take(0)
        .expect("读会话失败");
    assert_eq!(abandoned.len(), 1);
    assert!(abandoned[0].finished_at.is_some());

    let mut out = Vec::new();
    resume_flow(&db, device, &[], &mut no_input, &mut out)
        .await
        .expect("resume 列表失败");
    let text = String::from_utf8(out).expect("输出不是 UTF-8");
    assert!(text.contains("没有可续的会话。"), "{text}");
    assert!(
        text.contains("（另有 1 个未完成的练习 / 复习会话，不支持续刷）"),
        "{text}"
    );

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn eof_saves_progress_and_missing_questions_are_skipped() {
    let (db, dir) = test_db("skip").await;
    let device = "test-device";
    seed(&db, "s1", "常识判断", vec![source(2023, "选调", "卷C", 1)]).await;
    let q2 = seed(&db, "s2", "数量关系", vec![source(2023, "选调", "卷C", 2)]).await;

    let mut out = Vec::new();
    generate_flow(&db, &[], &mut out).await.expect("generate 失败");
    assert!(String::from_utf8(out)
        .unwrap()
        .contains("已生成/更新 1 份卷"));

    // EOF（管道关闭 / Ctrl-D）等价于 q：会话保持 active，cursor 不动
    let mut input = std::io::empty();
    let mut out = Vec::new();
    start_flow(&db, device, &["1".to_string()], &mut input, &mut out)
        .await
        .expect("开卷失败");
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("已保存进度（第 0/2 题）"), "{text}");
    let sessions: Vec<SessionCheck> = db
        .client()
        .query("SELECT * FROM practice_session")
        .await
        .expect("读会话失败")
        .take(0)
        .expect("读会话失败");
    assert_eq!(sessions.len(), 1);
    let session = &sessions[0];
    assert_eq!(session.status, "active");
    assert_eq!(session.cursor, 0);
    assert!(attempts_of(&db, &session.id).await.is_empty());

    // 快照里的题被删掉：加载失败就跳过并推进 cursor（防御性路径）
    db.client()
        .query("DELETE type::record('question', 's1')")
        .await
        .expect("删题失败")
        .check()
        .expect("删题失败");
    let mut input = std::io::Cursor::new(b"a\n".to_vec());
    let mut out = Vec::new();
    resume_flow(&db, device, &["1".to_string()], &mut input, &mut out)
        .await
        .expect("续刷失败");
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("（题目 question:s1 加载失败，跳过）"), "{text}");
    assert!(text.contains("交卷报告 · 卷C"), "{text}");

    let after = session_of(&db, &session.id).await;
    assert_eq!(after.status, "finished");
    assert_eq!(after.cursor, 2);
    assert_eq!(after.answered_count, 1);
    assert_eq!(after.correct_count, 1);
    let attempts = attempts_of(&db, &after.id).await;
    assert_eq!(attempts.len(), 1);
    assert_eq!(rid_key(&attempts[0].question), rid_key(&q2));
    assert_eq!(attempts[0].seq, Some(2), "题号按卷内位置，不随跳过漂移");

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 任意表的行数（体检用）。
async fn count_papers_of(db: &Db, table: &str) -> i64 {
    let rows: Vec<CountRow> = db
        .client()
        .query(format!("SELECT count() AS total FROM {table} GROUP ALL"))
        .await
        .expect("计数失败")
        .take(0)
        .expect("计数失败");
    rows.into_iter().next().map(|row| row.total).unwrap_or(0)
}
