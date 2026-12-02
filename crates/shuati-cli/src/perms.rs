//! 表级权限（schema v3）与「受限账号」切换说明。
//!
//! # 为什么有这个模块
//!
//! v1/v2 之后 9 张表全是 `PERMISSIONS NONE`（0002 显式写 NONE；0001 不写权限，
//! 而 4.0.1 默认即 NONE——线上 `INFO FOR DB` 逐条核对过）：只有 root 能读写，
//! CLI 也一直用 root 连库（`SHUATI_DB_USER` / `SHUATI_DB_PASS`）。要让 CLI 换成
//! 一个不持有 root 密码的账号，必须先有表级权限画像，否则受限账号连题库都读不到。
//! 本模块提供三样东西：
//!
//! * [`MIGRATION_SQL`]：`migrations/shuati/0003_permissions.surql` 的编译期内嵌，
//!   由迁移 runner 按序执行（`include_str!`，迁移文件是唯一真源）；
//! * [`restricted_user_ddl`]：建受限账号的 DDL 生成器；
//! * [`restriction_notes`]：把 CLI 切到受限账号的操作步骤与回滚路径。
//!
//! # 权限模型：SurrealDB 里「表级」与「行级」
//!
//! 权限挂在对象上，分三层，本迁移只碰最外层：
//!
//! * **表级** `DEFINE TABLE … PERMISSIONS FOR select/create/update/delete …`：
//!   四条子句各是 `NONE`（拒绝）/ `FULL`（放行）或 `WHERE <谓词>`。
//!   `WHERE` 就是所谓行级权限——逐行求值，谓词为真的行才可见/可改。
//! * **字段级** `DEFINE FIELD … PERMISSIONS …`：同形状，过滤的是字段。
//! * **主体**：root / namespace / database 这类**系统用户**走角色（OWNER、
//!   EDITOR、VIEWER）；`DEFINE ACCESS … TYPE RECORD` 签出来的 **record 用户**
//!   没有系统角色，永远逐行吃表级/字段级权限。
//!
//! # 4.0.1 实测：谁会吃表级权限，谁不会
//!
//! 判定写在 `surrealdb-core` 的 `action_is_checked` 里：**持有该动作所需角色
//! （View→VIEWER、Edit→EDITOR）且 actor level 覆盖目标库的系统用户，被整体
//! 豁免权限检查**。由此得到一张和直觉相反的矩阵（`tests/perms.rs` 逐条锁住）：
//!
//! | 主体 | 读 question | 写用户数据表 | 写 question/meta | DDL |
//! |---|---|---|---|---|
//! | root | ✅ | ✅ | ✅ | ✅ |
//! | db 用户 `ROLES EDITOR` | ✅ | ✅ | ✅（**豁免**） | ✅ |
//! | db 用户 `ROLES VIEWER` | ✅ | ✅ | ❌ | ❌ |
//! | record access 用户 | ✅ | ✅ | ❌ | ❌ |
//!
//! 两条要记住的推论：
//!
//! 1. **`EDITOR` 会把 0003 架空**：它持有 editor 角色 → 豁免 → 表级权限对它完全
//!    无效，连 `PERMISSIONS NONE` 的 `question` 都改得动、还能 `DEFINE TABLE`。
//!    它在本库内约等于 root，只是不再持有 root 密码。**不要把它当受限账号。**
//! 2. **`VIEWER` 才是那个受限账号**：它不持有 editor 角色 → 不豁免 → 每条表级
//!    权限都生效；而 `attempt` 等表的 `PERMISSIONS FULL` 仍然放行它的写入，所以
//!    CLI 读写都够用。它做不了 DDL（那需要 editor 角色），所以迁移只能用 root 跑。
//!
//! 「VIEWER 只读」是文档层面的说法，4.0.1 的实现不是这样：角色只决定"是否豁免
//! 权限检查"，不决定"能发什么语句"。以实测为准。
//!
//! # 为什么内容表只读、用户数据表可写
//!
//! `question` / `exam_paper` 是**内容**：由导入器以 root 写入，客户端只读。客户端
//! 对它们做写操作在任何场景下都是 bug，所以 `create/update/delete` 全 `NONE`——
//! 误写会被数据库直接挡掉，而不是靠代码自律。
//!
//! `practice_session` / `attempt` / `review_item` / `note` / `sync_device` /
//! `sync_cursor` 是**用户自己的数据**：CLI 每次作答都要写，受限账号必须能写。
//! `meta` 是元数据（`schema_version`），由迁移 runner 以 root 写，客户端只读。
//!
//! # 为什么这里不做行级 owner 校验
//!
//! 当前是**单用户场景**：一个库只有一个真人，用户数据的 id 是确定性的
//! （`review_item:<question>`、`note:<question>`……），没有第二个用户会和谁抢行。
//! 上 `WHERE owner = $auth.id` 要给 6 张表都加 `owner` 字段、回填历史数据，并让
//! 所有查询带上它——收益是"多用户时不串号"，代价是每次写入多一列、每次读取多
//! 一个谓词，而现在并没有第二个用户。
//!
//! 越权风险由「只有你自己有账号」承担：库在私人实例上，账号只有 root 与你。
//! 真要做多用户（前端直连、分享题库）时，正确顺序是：先给用户表加 `owner`，再把
//! 本文件里的 `FULL` 换成 `WHERE owner = $auth.id`，最后才发账号——不要先发账号
//! 再补谓词，那中间的窗口就是越权窗口。
//!
//! # 本迁移未应用到线上
//!
//! 本模块只**产出** SQL，不执行。应用到线上库是一次显式的人工动作：由迁移 runner
//! 以 root 连接执行 `0003_permissions.surql`，随后核对 `INFO FOR DB` 里 9 张表的
//! `PERMISSIONS` 与预期一致。回滚方式见 [`restriction_notes`]。

/// schema v3 迁移脚本：只改 9 张表的表级权限，不建表、不动字段/索引/数据。
///
/// 编译期内嵌 `migrations/shuati/0003_permissions.surql`——迁移文件是唯一真源，
/// 这里不复制一份 DDL，避免"代码里的权限"和"库里的权限"悄悄漂移。
pub const MIGRATION_SQL: &str = include_str!("../../../migrations/shuati/0003_permissions.surql");

/// 受限账号名允许的字符集：这些字符直接进 DDL，不做转义。
fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// 把账号名规整成安全的标识符：只保留 `[A-Za-z0-9_]`，其余字符变 `_`。
///
/// 名字是运维/配置给的，不是用户输入；规整之后拼出来的 DDL 里不可能出现注入。
/// 空名字（或全是非法字符）退化成 `shuati_cli`，避免拼出
/// `DEFINE USER  ON DATABASE` 这种语法错误。
fn normalize_user_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if is_ident_char(c) { c } else { '_' })
        .collect();
    if cleaned.trim_matches('_').is_empty() {
        "shuati_cli".to_string()
    } else {
        cleaned
    }
}

/// 把密码转义成单引号字符串字面量：`\` 与 `'` 都加反斜杠（SurrealQL 的转义
/// 规则）。密码里出现引号不会让 DDL 断句。
fn escape_password(pass: &str) -> String {
    let mut out = String::with_capacity(pass.len());
    for c in pass.chars() {
        match c {
            '\\' | '\'' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// 生成「受限账号」的建号 DDL：`DEFINE USER OVERWRITE <name> ON DATABASE … ROLES VIEWER`。
///
/// ## 为什么是 `VIEWER`，不是 `EDITOR`
///
/// 直觉会选 EDITOR（"只读的 VIEWER 当然写不了用户数据表"），4.0.1 实测正好相反：
///
/// * 角色只决定**是否豁免权限检查**——持有该动作所需角色的系统用户被整体豁免；
/// * `EDITOR` 持有 editor 角色 ⇒ 豁免 ⇒ 表级权限对它零约束，它能改 `question`、
///   能 `DEFINE TABLE`，等于库级 root。用它 = 0003 白写。
/// * `VIEWER` 不持有 editor 角色 ⇒ 不豁免 ⇒ 逐条吃表级权限：`question` 只读、
///   6 张用户表 `PERMISSIONS FULL` 照写不误、DDL 被 IAM 拒。
///
/// 矩阵的每一条都由 `crates/shuati-cli/tests/perms.rs` 用真引擎锁住；若哪天引擎改
/// 了豁免规则，那些测试会先红，再回来重新选角色。
///
/// ## 幂等
///
/// 用 `OVERWRITE`：重复执行不报 `The user 'x' already exists`，且顺便把密码轮换成
/// 新值——"重置口令"和"首次建号"是同一条语句。
///
/// `name` 会被 [`normalize_user_name`] 规整，`pass` 会被 [`escape_password`]
/// 转义，因此任意输入都能拼出合法 DDL。**本函数不保存任何密码**：它只做字符串
/// 拼接，密码从调用方（环境变量/密码管理器）来、到 DDL 里去，中间不落任何日志。
pub fn restricted_user_ddl(name: &str, pass: &str) -> String {
    let name = normalize_user_name(name);
    let pass = escape_password(pass);
    format!("DEFINE USER OVERWRITE {name} ON DATABASE PASSWORD '{pass}' ROLES VIEWER;")
}

/// 从 root 连接切到受限账号的操作步骤、自检与回滚。
///
/// 这段是给「要把线上 CLI 换账号」的人看的，不是给程序调用的——`&'static str`
/// 是为了能直接 `println!` 到终端，或在迁移报告里附上。
pub fn restriction_notes() -> &'static str {
    r#"切到受限账号：步骤、自检、回滚
================================

0. 先记住这条实测结论（4.0.1，tests/perms.rs 逐条锁住）
   · 表级权限不约束"持有该动作所需角色"的 database 用户：
     `ROLES EDITOR` 被整体豁免——它改得动 question、建得了表，等于库级 root。
     **不要拿它当受限账号，它会把 0003 架空。**
   · `ROLES VIEWER` 不持有 editor 角色，因此不豁免，逐条受表级权限约束：
     question/exam_paper/meta 写不动，6 张用户数据表因 PERMISSIONS FULL 照写不误，
     DDL 被 IAM 拒。record access 用户同理（且天生没有任何系统角色）。
   ⇒ 受限账号 = `DEFINE USER … ROLES VIEWER` + 0003 的表级权限，两者缺一不可：
     没有 0003（全是 NONE），VIEWER 连 attempt 都写不了；没有 VIEWER（用 EDITOR），
     0003 完全不起作用。

1. 先上迁移（root 连接，唯一写者）
   · 确认此刻没有任何受限账号在写：停掉同步进程/另一个 CLI 会话，只留迁移用的
     root 连接——0003 会整条重写 9 张表的表定义。
   · 由迁移 runner 以 root 执行 migrations/shuati/0003_permissions.surql；重复执行
     安全（DEFINE TABLE OVERWRITE，第二次起结果不变）。
   · VIEWER 账号**不能**跑迁移（DDL 需要 editor 角色，会吃到 IAM error），
     迁移永远用 root。
   · 核对 INFO FOR DB 的 tables：question/exam_paper/meta 应为
         DEFINE TABLE <t> … PERMISSIONS FOR select FULL, FOR create, update, delete NONE
     其余 6 张应为
         DEFINE TABLE <t> … PERMISSIONS FULL
     每张表的 TYPE/SCHEMAFULL 应与迁移前一致（迁移文件显式重复了它们）。

2. 建号（root 连接）
   · 用 perms::restricted_user_ddl(名字, 密码) 生成的语句，例如：
         DEFINE USER OVERWRITE shuati_cli ON DATABASE PASSWORD '…' ROLES VIEWER;
   · OVERWRITE 让"首次建号"和"轮换口令"是同一条语句；口令别写进 git，放环境
     变量或密码管理器。该账号只出现在 INFO FOR DB 的 users 里，不在 INFO FOR ROOT。

3. 客户端要改一行（不在 perms 模块写域内）
   · crates/shuati-cli/src/db.rs 的 connect() 现在固定 signin(Root{…})；database
     用户不能走 Root 通道，必须改成 signin(Database{ namespace, database,
     username, password })。这一步必须和换账号同时上线，否则 CLI 会以
     "There was a problem with authentication" 直接起不来。
   · 建议按环境变量/连接串选择 Root 还是 Database，保留 root 回退路径。

4. 设环境变量
   · SHUATI_DB_USER=<新账号>   SHUATI_DB_PASS=<新口令>

5. 自检（每项都跑，看到预期结果才算切换成功）
   · shuati stats            → 只读路径：question/meta 的 SELECT 必须成功
   · shuati practice <模块>  → 写路径：practice_session/attempt/review_item 写入成功
   · shuati review           → 读写混合：review_item 的 UPSERT 与到期列表
   · 可选：同步一轮，确认 sync_device / sync_cursor 可写
   · 反向自检：UPDATE question:1 … → 返回空数组（被表级权限静默过滤），回 root
     复核题干没变。这不是 bug，正是 0003 在起作用。
   · 如果反向自检"改成功了"，说明账号拿的是 EDITOR 而不是 VIEWER——立刻换掉。

6. 回滚（任何一步不对就退回 root，别在受限账号上排查）
   · 把 SHUATI_DB_USER / SHUATI_DB_PASS 改回 root 凭据，重启 CLI 即可；迁移本身
     不需要回滚——0003 对 root 行为无影响。
   · 要连权限一起回退到 v2：重跑
         DEFINE TABLE OVERWRITE <t> … PERMISSIONS NONE;
     （9 张表，或按 0003 之前的 INFO FOR DB 输出恢复。）
   · 账号不再需要时：REMOVE USER <name> ON DATABASE;

附录 (B)：record access 路线（不给系统角色，最小权限的另一种写法）
   · root 下建一个用户记录与一个 access：
         CREATE app_user:cli SET name = 'cli', password = crypto::argon2::generate('<口令>');
         DEFINE ACCESS cli ON DATABASE TYPE RECORD
           SIGNIN ( SELECT * FROM app_user WHERE password = $password )
           DURATION FOR TOKEN 1h, FOR SESSION 1h;
   · 客户端改用 signin(Record { namespace, database, access, params })。
   · 表级权限矩阵与 VIEWER 相同（内容只读、用户表可写、DDL 被拒），区别是它没有
     任何 database 级角色，账号体系归应用自己管；代价是要自己维护用户记录与口令
     哈希，且同样不能跑迁移（迁移仍需 root）。"#
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 迁移脚本里必须出现的 9 张表，以及它们的权限画像。
    const CONTENT_TABLES: [&str; 3] = ["question", "exam_paper", "meta"];
    const USER_TABLES: [&str; 6] = [
        "practice_session",
        "attempt",
        "review_item",
        "note",
        "sync_device",
        "sync_cursor",
    ];

    /// 迁移里**真正会执行**的部分：剥掉 `--` 注释行。
    ///
    /// 注释里会为了解释而提到 `IF NOT EXISTS`、`NONE` 这些词，逐字扫描正文前
    /// 必须先去掉注释，否则测的是散文而不是 SQL。
    fn sql_only() -> String {
        MIGRATION_SQL
            .lines()
            .filter(|line| !line.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 取某张表那条 `DEFINE TABLE OVERWRITE …` 语句，空白归一化后返回。
    ///
    /// 归一化是必要的：语句在文件里为了可读性折行，而断言只关心语义。
    fn table_statement(table: &str) -> String {
        let sql = sql_only();
        let needle = format!("DEFINE TABLE OVERWRITE {table} ");
        let start = sql
            .find(&needle)
            .unwrap_or_else(|| panic!("迁移里找不到 `{needle}`"));
        let end = sql[start..]
            .find(';')
            .map_or(sql.len(), |offset| start + offset);
        sql[start..end]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// 每张表都必须被 `DEFINE TABLE OVERWRITE` 覆盖到，且只出现一次——
    /// 少一张就是漏配，多一张说明有人手改过文件。
    #[test]
    fn migration_covers_every_table_exactly_once() {
        let sql = sql_only();
        for table in CONTENT_TABLES.iter().chain(USER_TABLES.iter()) {
            let needle = format!("DEFINE TABLE OVERWRITE {table} ");
            let count = sql.matches(&needle).count();
            assert_eq!(count, 1, "迁移里 {table} 应恰好出现一次，实际 {count} 次");
        }
    }

    /// 幂等靠的是 OVERWRITE，不能被 `IF NOT EXISTS` 换掉——那会保留旧权限。
    #[test]
    fn migration_uses_overwrite_not_if_not_exists() {
        let sql = sql_only();
        assert!(
            !sql.contains("IF NOT EXISTS"),
            "0003 必须用 OVERWRITE 覆盖权限；IF NOT EXISTS 会跳过已存在的表、保留旧权限"
        );
        assert_eq!(
            sql.matches("DEFINE TABLE OVERWRITE").count(),
            9,
            "9 张表都应走 DEFINE TABLE OVERWRITE"
        );
    }

    /// 内容表只读：select 放开，写三条锁死。
    #[test]
    fn content_tables_are_read_only() {
        for table in CONTENT_TABLES {
            let stmt = table_statement(table);
            assert!(
                stmt.contains("FOR select FULL"),
                "{table} 应允许读，实际：{stmt}"
            );
            assert!(
                stmt.contains("FOR create, update, delete NONE"),
                "{table} 的写操作应被拒绝，实际：{stmt}"
            );
        }
    }

    /// 用户数据表可读写。
    #[test]
    fn user_tables_are_read_write() {
        for table in USER_TABLES {
            let stmt = table_statement(table);
            assert!(
                stmt.contains("PERMISSIONS FULL"),
                "{table} 应可读写，实际：{stmt}"
            );
        }
    }

    /// 迁移不能悄悄改表模式：OVERWRITE 是整条重写，漏写 SCHEMAFULL 会把强 schema
    /// 降级成 SCHEMALESS（4.0.1 实测的坑，见迁移文件头注释）。
    #[test]
    fn migration_keeps_schema_mode() {
        for table in CONTENT_TABLES.iter().chain(USER_TABLES.iter()) {
            let stmt = table_statement(table);
            let expected = if *table == "meta" {
                "SCHEMALESS"
            } else {
                "SCHEMAFULL"
            };
            assert!(
                stmt.contains(expected),
                "{table} 应保持 {expected}，实际：{stmt}"
            );
        }
    }

    /// 受限账号必须是 VIEWER：EDITOR 持有 editor 角色、被整体豁免表级权限，
    /// 用它等于把 0003 架空（实测矩阵见模块文档与 tests/perms.rs）。
    #[test]
    fn restricted_user_is_viewer_not_editor() {
        let ddl = restricted_user_ddl("shuati_cli", "placeholder");
        assert!(
            ddl.starts_with("DEFINE USER OVERWRITE shuati_cli ON DATABASE"),
            "{ddl}"
        );
        assert!(ddl.contains("ROLES VIEWER"), "受限账号必须是 VIEWER：{ddl}");
        assert!(
            !ddl.contains("ROLES EDITOR"),
            "EDITOR 会豁免表级权限，不能用：{ddl}"
        );
        assert!(ddl.ends_with(';'), "DDL 应以分号结尾：{ddl}");
    }

    #[test]
    fn user_ddl_escapes_password() {
        let ddl = restricted_user_ddl("shuati_cli", "p'a\\ss");
        assert!(
            ddl.contains(r"PASSWORD 'p\'a\\ss'"),
            "引号与反斜杠必须转义，否则口令会截断 DDL：{ddl}"
        );
    }

    #[test]
    fn user_name_is_normalized_into_safe_identifier() {
        // 空名/怪字符不能拼出 `DEFINE USER  ON DATABASE` 这种断句 DDL
        assert!(restricted_user_ddl("", "p").contains("DEFINE USER OVERWRITE shuati_cli "));
        assert!(restricted_user_ddl("a b; DROP", "p").contains("DEFINE USER OVERWRITE a_b__DROP "));
        // 合法名字原样保留，避免改名把已有账号弄丢
        assert!(restricted_user_ddl("cli_2", "p").contains("DEFINE USER OVERWRITE cli_2 "));
    }

    #[test]
    fn notes_cover_switch_selfcheck_rollback_and_role_trap() {
        let notes = restriction_notes();
        for anchor in [
            "DEFINE USER OVERWRITE",
            "SHUATI_DB_USER",
            "stats",
            "回滚",
            "record",
            "VIEWER",
            "EDITOR",
            "不约束",
        ] {
            assert!(notes.contains(anchor), "切换说明缺少 `{anchor}`");
        }
    }
}
