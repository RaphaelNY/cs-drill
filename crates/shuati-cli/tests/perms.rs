//! 0003 表级权限的**实测**（`mem://` 内存库，不碰线上）。
//!
//! 为什么是独立集成测试而不是 `src/perms.rs` 里的 `#[cfg(test)]`：
//! `perms` 模块要等 Lead 在 `lib.rs` 登记后才参与编译，而这里验的是"0003 跑在
//! 真 SurrealDB 4.0.1 上的语义"，现在就要能跑。`tests/` 下的文件是独立编译单元，
//! `cargo test -p shuati-cli --offline --test perms` 即可，不用动 `lib.rs`。
//!
//! 同理，这里不 `use shuati_cli::perms::MIGRATION_SQL`，而是 `include_str!` 同一份
//! 迁移文件——验的是同一份字节。Lead 登记模块后可以换成常量，语义等价。
//!
//! 断言的取舍：**以实测为准**。4.0.1 的权限豁免规则和不少人的直觉相反（见
//! `viewer_is_checked_against_table_permissions` 与
//! `editor_bypasses_table_permissions_because_of_its_role` 的注释），所以这里锁的
//! 是"引擎实际怎么判"，不是"文档说应该怎么判"。

use std::collections::BTreeMap;

use surrealdb::engine::any::Any;
use surrealdb::opt::auth::{Database, Record, Root};
use surrealdb::types::{Value, Variables};
use surrealdb::Surreal;

/// 被测迁移：与 `perms::MIGRATION_SQL` 内嵌的是同一个文件。
const MIGRATION_0003: &str = include_str!("../../../migrations/shuati/0003_permissions.surql");

/// v2 schema。已应用到线上、内容是冻结的，直接内嵌真文件——这样测的是
/// "0003 落在 v2 真 schema 上"会发生什么，而不是一个简化的玩具 schema。
const MIGRATION_0002: &str = include_str!("../../../migrations/shuati/0002_m2_m3_m4.surql");

/// v1 基线的 `meta` + `question`（**抄自** `0001_baseline.surql`，故意内联）。
///
/// 不 `include_str!` 0001：那个文件属于另一个写域（迁移 runner 正在抽它），测试
/// 不能因为它的存在、改名或重排而红。字段清单是已上线的稳定事实，抄一份反而让
/// 这个测试自证"0003 只改权限、没动字段"。
const BASELINE_V1: &str = "
DEFINE TABLE IF NOT EXISTS meta SCHEMALESS;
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
DEFINE INDEX IF NOT EXISTS idx_question_hash ON question FIELDS hash UNIQUE;
DEFINE INDEX IF NOT EXISTS idx_question_module ON question FIELDS module;
DEFINE INDEX IF NOT EXISTS idx_question_weight ON question FIELDS weight;
";

/// 两条题 + 一条版本记录：够验读，也够验"改不动"。
const SEED: &str = "
CREATE question:1 SET module = '数量关系', qtype = 'single', stem = 's1',
  options = [{ key: 'A', text: '甲' }], answer = ['A'],
  sources = [], weight = 1, tags = [], images = [], hash = 'h-1', dup_candidates = [];
CREATE question:2 SET module = '资料分析', qtype = 'single', stem = 's2',
  options = [{ key: 'A', text: '乙' }], answer = ['B'],
  sources = [], weight = 2, tags = [], images = [], hash = 'h-2', dup_candidates = [];
UPSERT meta:schema_version SET app = 'shuati', version = 2, updated_at = time::now();
";

/// 一条满足 v2 必填字段的作答记录。`attempt` 是 SCHEMAFULL，少一个字段就会被类型
/// 错误挡住——那会被误读成"权限拒绝"，所以这里一次写全。
const CREATE_ATTEMPT: &str = "CREATE attempt SET question = question:1, mode = 'practice', \
     chosen = ['A'], correct = true, elapsed_ms = 1200, \
     answered_at = time::now(), created_at = time::now(), updated_at = time::now();";

/// 受限账号的建号语句。形状与 `perms::restricted_user_ddl` 一致（模块登记前不能
/// 直接调它）；登记后应换调那个函数，避免两处漂移。
const VIEWER_DDL: &str =
    "DEFINE USER OVERWRITE perms_viewer ON DATABASE PASSWORD 'viewer-pass' ROLES VIEWER;";

/// 对照组：数据库级 **EDITOR**。用它证明"角色选错就把 0003 架空"。
const EDITOR_DDL: &str =
    "DEFINE USER OVERWRITE perms_editor ON DATABASE PASSWORD 'editor-pass' ROLES EDITOR;";

// ---------------------------------------------------------------- 基础设施

/// 开一个内存库并选好 ns/db。
///
/// `mem://` 每次 `connect` 都是一份全新存储，测试之间互不污染；嵌入式引擎初始是
/// "未认证 + auth 关闭"，所以这一步拿到的是 owner 级会话，用来铺 schema。
async fn boot() -> Surreal<Any> {
    let db = surrealdb::engine::any::connect("mem://")
        .await
        .expect("内存引擎可用");
    db.use_ns("shuati").use_db("main").await.expect("选库失败");
    db
}

/// 铺 v1 + v2 + 种子数据，并建一个 root 账号（嵌入式库要真有 root 用户，
/// `signin(Root)` 才会通过，见 `crates/shuati-cli/src/paper.rs` 的同一手法）。
async fn prepared() -> Surreal<Any> {
    let db = boot().await;
    exec(
        &db,
        "DEFINE USER root ON ROOT PASSWORD 'root-pw' ROLES OWNER;",
    )
    .await
    .expect("建 root 用户");
    for (label, sql) in [("v1", BASELINE_V1), ("v2", MIGRATION_0002), ("seed", SEED)] {
        exec(&db, sql)
            .await
            .unwrap_or_else(|e| panic!("{label} 应用失败：{e}"));
    }
    db
}

/// 执行一段 SQL；`Err` 里带引擎原文，方便断言"被拒"时看清理由。
///
/// `Response::check()` 成功时把结果集原样返回（`Result<IndexedResults>`），
/// 这里只关心"有没有错"，所以 `map(|_| ())` 把载荷丢掉。
async fn exec(db: &Surreal<Any>, sql: &str) -> Result<(), String> {
    match db.query(sql).await {
        Ok(res) => res.check().map(|_| ()).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// 执行并断言成功（失败时把 SQL 一起打出来）。
async fn exec_ok(db: &Surreal<Any>, sql: &str) {
    if let Err(e) = exec(db, sql).await {
        panic!("预期成功但被拒：{sql}\n=> {e}");
    }
}

async fn signin_root(db: &Surreal<Any>) {
    db.signin(Root {
        username: "root".into(),
        password: "root-pw".into(),
    })
    .await
    .expect("root 登录失败");
    db.use_ns("shuati").use_db("main").await.expect("选库失败");
}

/// 数据库用户登录（受限账号走这条；`db::connect` 目前固定 `signin(Root)`，
/// 换账号时那一处代码要跟着改成这个形状）。
async fn signin_db(db: &Surreal<Any>, username: &str, password: &str) {
    db.signin(Database {
        namespace: "shuati".into(),
        database: "main".into(),
        username: username.into(),
        password: password.into(),
    })
    .await
    .unwrap_or_else(|e| panic!("database 用户 {username} 登录失败：{e}"));
    db.use_ns("shuati").use_db("main").await.expect("选库失败");
}

/// record access 用户登录（`DEFINE ACCESS … TYPE RECORD` 那条路）。
async fn signin_record(db: &Surreal<Any>, access: &str, password: &str) {
    let mut params = Variables::new();
    params.insert("password", password);
    db.signin(Record {
        namespace: "shuati".into(),
        database: "main".into(),
        access: access.into(),
        params,
    })
    .await
    .unwrap_or_else(|e| panic!("record access {access} 登录失败：{e}"));
    db.use_ns("shuati").use_db("main").await.expect("选库失败");
}

/// `INFO FOR DB` 里的 `tables` 表：表名 → 该表的 `DEFINE TABLE …` 回显。
async fn table_defs(db: &Surreal<Any>) -> BTreeMap<String, String> {
    let info: Value = db
        .query("INFO FOR DB;")
        .await
        .expect("INFO FOR DB 失败")
        .take(0)
        .expect("取结果失败");
    let Value::Object(root) = info else {
        panic!("INFO FOR DB 不是对象：{info:?}")
    };
    let Some(Value::Object(tables)) = root.get("tables") else {
        panic!("INFO FOR DB 里没有 tables")
    };
    tables
        .iter()
        .filter_map(|(name, def)| match def {
            Value::String(s) => Some((name.clone(), s.clone())),
            _ => None,
        })
        .collect()
}

/// 取单个标量（`SELECT VALUE count() …` 这类），拿不到就 panic。
///
/// 注意：计数一律带 `GROUP ALL`。`SELECT VALUE count() FROM t WHERE …` 在
/// WHERE 命中 0 行时**不返回任何行**（聚合没有输入），`pop()` 会拿空——那会被
/// 误读成"断言失败"；`GROUP ALL` 保证恒有 `[0]`。
async fn scalar(db: &Surreal<Any>, sql: &str) -> i64 {
    let mut rows: Vec<i64> = db
        .query(sql)
        .await
        .unwrap_or_else(|e| panic!("{sql} 发送失败：{e}"))
        .take(0)
        .unwrap_or_else(|e| panic!("{sql} 解析失败：{e}"));
    rows.pop().unwrap_or_else(|| panic!("{sql} 没有返回行"))
}

/// 某条题干的当前值（用于"到底改没改"的复核）。
async fn stem_of(db: &Surreal<Any>, id: &str) -> Option<String> {
    let mut rows: Vec<String> = db
        .query(format!("SELECT VALUE stem FROM {id};"))
        .await
        .unwrap_or_else(|e| panic!("读 {id} 失败：{e}"))
        .take(0)
        .unwrap_or_else(|e| panic!("读 {id} 解析失败：{e}"));
    rows.pop()
}

// ------------------------------------------------------------------- 测试

/// 0003 覆盖全部 9 张表，重复执行不报错，且**表定义与预期逐字一致**。
///
/// 逐字断言不是为了好看：`DEFINE TABLE OVERWRITE` 是整条重写，漏写 `SCHEMAFULL`
/// 会把强 schema 悄悄降级成 SCHEMALESS。这个测试同时锁住"权限写对了"和
/// "schema 模式没被顺手改掉"。
#[tokio::test]
async fn migration_is_idempotent_and_sets_expected_permissions() {
    let db = prepared().await;
    exec_ok(&db, MIGRATION_0003).await;
    // 幂等：第二遍、第三遍都不报错（OVERWRITE = 覆盖成同一状态，不是 IF NOT EXISTS 的跳过）
    exec_ok(&db, MIGRATION_0003).await;
    exec_ok(&db, MIGRATION_0003).await;

    let defs = table_defs(&db).await;
    let read_only_tail = "PERMISSIONS FOR select FULL, FOR create, update, delete NONE";
    let expected = [
        (
            "question",
            format!("DEFINE TABLE question TYPE NORMAL SCHEMAFULL {read_only_tail}"),
        ),
        (
            "exam_paper",
            format!("DEFINE TABLE exam_paper TYPE NORMAL SCHEMAFULL {read_only_tail}"),
        ),
        (
            "meta",
            format!("DEFINE TABLE meta TYPE ANY SCHEMALESS {read_only_tail}"),
        ),
        (
            "practice_session",
            "DEFINE TABLE practice_session TYPE NORMAL SCHEMAFULL PERMISSIONS FULL".to_string(),
        ),
        (
            "attempt",
            "DEFINE TABLE attempt TYPE NORMAL SCHEMAFULL PERMISSIONS FULL".to_string(),
        ),
        (
            "review_item",
            "DEFINE TABLE review_item TYPE NORMAL SCHEMAFULL PERMISSIONS FULL".to_string(),
        ),
        (
            "note",
            "DEFINE TABLE note TYPE NORMAL SCHEMAFULL PERMISSIONS FULL".to_string(),
        ),
        (
            "sync_device",
            "DEFINE TABLE sync_device TYPE NORMAL SCHEMAFULL PERMISSIONS FULL".to_string(),
        ),
        (
            "sync_cursor",
            "DEFINE TABLE sync_cursor TYPE NORMAL SCHEMAFULL PERMISSIONS FULL".to_string(),
        ),
    ];
    for (table, want) in expected {
        let got = defs
            .get(table)
            .unwrap_or_else(|| panic!("库里没有表 {table}：{defs:?}"));
        assert_eq!(got, &want, "表 {table} 的权限画像不对");
    }
    assert_eq!(defs.len(), 9, "只有这 9 张表：{defs:?}");

    // 改权限不能动数据，也不能把索引带走（索引是独立的 DEFINE INDEX）
    assert_eq!(
        scalar(&db, "SELECT VALUE count() FROM question GROUP ALL;").await,
        2
    );
    let question_info = format!(
        "{:?}",
        db.query("INFO FOR TABLE question;")
            .await
            .expect("INFO FOR TABLE 失败")
            .take::<Value>(0)
            .expect("取结果失败")
    );
    assert!(
        question_info.contains("idx_question_hash"),
        "唯一索引被 OVERWRITE 抹掉了：{question_info}"
    );
}

/// root 不受表级权限约束：内容表照样能改能删。
#[tokio::test]
async fn root_bypasses_table_permissions() {
    let db = prepared().await;
    exec_ok(&db, MIGRATION_0003).await;
    signin_root(&db).await;

    exec_ok(&db, "UPDATE question:1 SET stem = 'root-edit';").await;
    assert_eq!(
        stem_of(&db, "question:1").await.as_deref(),
        Some("root-edit")
    );
    exec_ok(&db, "DELETE question:2;").await;
    assert_eq!(
        scalar(&db, "SELECT VALUE count() FROM question GROUP ALL;").await,
        1
    );
    exec_ok(&db, CREATE_ATTEMPT).await;
    assert_eq!(
        scalar(&db, "SELECT VALUE count() FROM attempt GROUP ALL;").await,
        1
    );
}

/// **受限账号 = database 用户 + `ROLES VIEWER`**。
///
/// 这是本文件最重要的实测结论，和"VIEWER 是只读角色"的直觉相反：
/// 4.0.1 的判定是"持有该动作需要的角色就**豁免**权限检查"
///（`surrealdb-core` 的 `action_is_checked`）。EDITOR 持有 editor 角色 → 豁免 →
/// 表级权限对它完全无效；VIEWER **不**持有 editor 角色 → 不豁免 → 表级权限逐条
/// 生效。于是：
///   · `attempt` 等表 `PERMISSIONS FULL` → VIEWER 能写（所以 CLI 能用它）；
///   · `question` 等表写操作 `NONE` → VIEWER 写不动（所以要 0003）；
///   · DDL 需要 editor 角色 → VIEWER 做不了（所以它当不了"root 替身"）。
#[tokio::test]
async fn viewer_is_checked_against_table_permissions() {
    let db = prepared().await;
    exec_ok(&db, MIGRATION_0003).await;
    signin_root(&db).await;
    exec_ok(&db, VIEWER_DDL).await;

    signin_db(&db, "perms_viewer", "viewer-pass").await;

    // —— 允许：读内容表、读写用户数据表
    assert_eq!(
        scalar(&db, "SELECT VALUE count() FROM question GROUP ALL;").await,
        2,
        "读题库"
    );
    assert_eq!(
        scalar(&db, "SELECT VALUE count() FROM meta GROUP ALL;").await,
        1,
        "读元数据"
    );
    exec_ok(&db, CREATE_ATTEMPT).await;
    exec_ok(&db, "UPDATE attempt SET correct = false;").await;
    exec_ok(
        &db,
        "UPSERT note:1 SET question = question:1, favorite = true, content = 'viewer 写的',
             created_at = time::now(), updated_at = time::now();",
    )
    .await;
    exec_ok(
        &db,
        "UPSERT sync_device:1 SET device_name = 'probe', platform = 'mac',
             last_seen_at = time::now(), created_at = time::now(), updated_at = time::now();",
    )
    .await;
    exec_ok(
        &db,
        "CREATE practice_session SET mode = 'practice', status = 'active',
             order_mode = 'random', weighted = true, question_count = 1, questions = [question:1],
             cursor = 0, answered_count = 0, correct_count = 0, started_at = time::now(),
             elapsed_ms = 0, created_at = time::now(), updated_at = time::now();",
    )
    .await;

    // —— 拒绝：内容表与元数据的写。注意"被拒"在 SurrealDB 里常常是**静默过滤**
    //（返回空数组而不是报错），所以真正的断言是"回 root 复核，数据没变"。
    exec_ok(&db, "UPDATE question:1 SET stem = 'viewer-edit';").await;
    exec_ok(&db, "DELETE question:2;").await;
    exec_ok(
        &db,
        "CREATE question:99 SET module = 'x', qtype = 'single', stem = 'x',
             options = [{ key: 'A', text: 'x' }], answer = [],
             sources = [], weight = 0, tags = [], images = [], hash = 'h-99', dup_candidates = [];",
    )
    .await;
    exec_ok(&db, "UPDATE meta:schema_version SET version = 99;").await;
    exec_ok(
        &db,
        "CREATE exam_paper SET title = 't', year = 2024, region = 'r', modules = [],
             content_hash = 'ch', question_count = 0, questions = [],
             created_at = time::now(), updated_at = time::now();",
    )
    .await;

    // —— 拒绝：DDL 这一类硬错误（需要 editor 角色，VIEWER 直接吃 IAM error）
    let ddl = exec(&db, "DEFINE TABLE viewer_evil SCHEMAFULL;").await;
    assert!(ddl.is_err(), "VIEWER 不该能建表：{ddl:?}");
    let remove = exec(&db, "REMOVE TABLE question;").await;
    assert!(remove.is_err(), "VIEWER 不该能删表：{remove:?}");

    // —— 回 root 复核：内容原样，用户数据确实是 VIEWER 写进去的
    signin_root(&db).await;
    assert_eq!(
        scalar(&db, "SELECT VALUE count() FROM question GROUP ALL;").await,
        2,
        "题目被删了"
    );
    assert_eq!(
        stem_of(&db, "question:1").await.as_deref(),
        Some("s1"),
        "题干预被改了"
    );
    assert!(
        stem_of(&db, "question:99").await.is_none(),
        "凭空多出一条题"
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT VALUE count() FROM meta WHERE version = 99 GROUP ALL;"
        )
        .await,
        0,
        "meta 被改了"
    );
    assert_eq!(
        scalar(&db, "SELECT VALUE count() FROM attempt GROUP ALL;").await,
        1,
        "VIEWER 应该能写 attempt"
    );
    assert_eq!(
        scalar(&db, "SELECT VALUE count() FROM note GROUP ALL;").await,
        1
    );
    assert_eq!(
        scalar(&db, "SELECT VALUE count() FROM sync_device GROUP ALL;").await,
        1
    );
    assert_eq!(
        scalar(&db, "SELECT VALUE count() FROM practice_session GROUP ALL;").await,
        1
    );
    assert!(
        !table_defs(&db).await.contains_key("viewer_evil"),
        "VIEWER 把表建出来了"
    );
}

/// 对照组：**`ROLES EDITOR` 会把 0003 架空**。
///
/// 记录的是引擎的实测行为（editor 角色整体豁免权限检查），不是我们想要的语义。
/// 如果哪天它变红，说明引擎改了豁免规则——那时请回来重新评估
/// `perms::restricted_user_ddl` 该给什么角色，而不是把断言改成"通过"。
#[tokio::test]
async fn editor_bypasses_table_permissions_because_of_its_role() {
    let db = prepared().await;
    exec_ok(&db, MIGRATION_0003).await;
    signin_root(&db).await;
    exec_ok(&db, EDITOR_DDL).await;

    signin_db(&db, "perms_editor", "editor-pass").await;
    exec_ok(&db, "UPDATE question:1 SET stem = 'editor-edit';").await;
    assert_eq!(
        stem_of(&db, "question:1").await.as_deref(),
        Some("editor-edit"),
        "4.0.1 实测：EDITOR 豁免表级权限，应当改得动 question（该断言变红说明引擎规则变了）"
    );
    exec_ok(&db, "DEFINE TABLE editor_evil SCHEMAFULL;").await;
}

/// record access 用户（`DEFINE ACCESS … TYPE RECORD`）拿到同一张权限矩阵，
/// 且天生做不了 DDL——这是"真正的最小权限"路线（`restriction_notes` 附录 B）
/// 的实测依据。
#[tokio::test]
async fn record_user_gets_same_matrix_without_ddl() {
    let db = prepared().await;
    exec_ok(&db, MIGRATION_0003).await;
    signin_root(&db).await;
    exec_ok(
        &db,
        "CREATE app_user:cli SET name = 'cli', password = 'cli-pass';",
    )
    .await;
    exec_ok(
        &db,
        "DEFINE ACCESS cli ON DATABASE TYPE RECORD \
         SIGNIN ( SELECT * FROM app_user WHERE password = $password ) \
         DURATION FOR TOKEN 1h, FOR SESSION 1h;",
    )
    .await;

    signin_record(&db, "cli", "cli-pass").await;

    // 允许
    assert_eq!(
        scalar(&db, "SELECT VALUE count() FROM question GROUP ALL;").await,
        2
    );
    exec_ok(&db, CREATE_ATTEMPT).await;
    // 拒绝（写内容表 / 元数据 / DDL）
    exec_ok(&db, "UPDATE question:1 SET stem = 'record-edit';").await;
    exec_ok(&db, "DELETE question:2;").await;
    exec_ok(&db, "CREATE meta:x SET v = 1;").await;
    assert!(
        exec(&db, "DEFINE TABLE record_evil SCHEMAFULL;")
            .await
            .is_err(),
        "record 用户不该能建表"
    );

    // 回 root 复核
    signin_root(&db).await;
    assert_eq!(stem_of(&db, "question:1").await.as_deref(), Some("s1"));
    assert_eq!(
        scalar(&db, "SELECT VALUE count() FROM question GROUP ALL;").await,
        2
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT VALUE count() FROM meta WHERE id = meta:x GROUP ALL;"
        )
        .await,
        0
    );
    assert_eq!(
        scalar(&db, "SELECT VALUE count() FROM attempt GROUP ALL;").await,
        1,
        "record 用户应该能写 attempt"
    );
}
