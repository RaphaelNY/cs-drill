-- ============================================================
-- 0003_permissions.surql
-- namespace: shuati   database: main
-- 版本: 3
-- 覆盖: 9 张表的**表级权限**（只改权限；不建表、不动字段/索引/数据）
-- 原则: 用 `DEFINE TABLE OVERWRITE … PERMISSIONS …` 全量重写表定义，
--       重复执行 = 覆盖成同一状态（幂等），见下方"幂等机制"
-- ============================================================
--
-- 为什么需要这一版
-- ----------------
-- v1/v2 之后 9 张表全是 `PERMISSIONS NONE`（0002 显式写 NONE；0001 不写权限，
-- 而 4.0.1 的默认值就是 NONE——线上 INFO FOR DB 已核对：9 张表逐条 NONE）：
-- 只有 root 能读写，CLI 也一直用 root 连库。设计文档
-- docs/plan/2026-11-27-shuati-m2-m4-schema.md 第 9 节待决项 #2 就是这件事：
-- 引入受限账号后，必须补一份表级权限画像，否则受限账号连"读题库"都做不到。
--
-- 权限画像（9 张表）
-- ------------------
--   内容表（只读；由导入器以 root 写入，客户端只读）：
--     question        select FULL, create/update/delete NONE
--     exam_paper      select FULL, create/update/delete NONE
--   元数据表（只读；schema_version 等，由迁移 runner 以 root 写入）：
--     meta            select FULL, create/update/delete NONE
--   用户数据表（读写；客户端自己的作答/复习/笔记/同步状态）：
--     practice_session  FULL
--     attempt           FULL
--     review_item       FULL
--     note              FULL
--     sync_device       FULL
--     sync_cursor       FULL
--
--   root 不受表级权限约束（4.0.1 实测：root 会话的权限检查被整体豁免）。
--
-- 重要实测事实（4.0.1，2026-11-30 实测，详见 crates/shuati-cli/src/perms.rs
-- 与 crates/shuati-cli/tests/perms.rs，每条都有对应的测试锁住）
-- ----------------------------------------------------------------------
--   表级权限**只约束"不持有该动作所需角色"的主体**。4.0.1 的判定是
--   `action_is_checked`：持有 editor 角色的系统用户被整体豁免，于是——
--     · `ROLES EDITOR` 的 database 用户：豁免 → 能改 question、能 DDL，
--       连 `PERMISSIONS NONE` 都挡不住它。它等于库级 root，**不是受限账号**，
--       用它会把这整份表级权限架空。
--     · `ROLES VIEWER` 的 database 用户：不豁免 → 逐条吃下表这 9 条权限。
--       它写不动 question/exam_paper/meta，但 6 张 `PERMISSIONS FULL` 的用户
--       数据表照写不误（CLI 的读写刚好都够），且 DDL 被 IAM 拒（所以迁移只能
--       用 root 跑）。
--     · record access 用户（`DEFINE ACCESS … TYPE RECORD`）：同样逐条受约束，
--       天生没有系统角色，也做不了 DDL。
--   ⇒ 本文件是"让 VIEWER 账号变成最小权限账号"的那一半，另一半是
--     perms::restricted_user_ddl()（`ROLES VIEWER`），两半缺一不可：
--     没有本文件（全是 NONE），VIEWER 连 attempt 都写不了；没有 VIEWER（换成
--     EDITOR），本文件完全不起作用。
--
-- 应用前必读
-- ----------
--   ⚠ 应用它之前先确认没有任何受限账号正在做写操作：本文件会整条重写 9 张表
--     的表定义（权限、schema 模式一并落定），执行期间请只保留 root 连接
--     （迁移 runner 的连接），不要同时跑另一个持受限账号的 CLI/同步进程。
--   ✅ 已应用到线上 `shuati/main`：2026-11-30，由迁移 runner（root 连接）在事务内执行，
--      schema version 2 → 3。应用后核对：9 张表权限与预期一致、各表字段/索引数量与
--      应用前逐项相同（question 25 字段 3 索引、exam_paper 14/3、attempt 14/5 …）、
--      数据量不变（question 28,665 / exam_paper 515 / 用户数据表 0）。
--      受限账号实测（ROLES VIEWER + 临时账号，测完即删）：CLI 以
--      `SHUATI_DB_AUTH=database` 能读题库、能写 attempt/review_item；DDL 被拒。
--   ⚠ 回滚 = 对 9 张表重跑 `DEFINE TABLE OVERWRITE … PERMISSIONS NONE`
--      （等价于 v2 状态；root 行为不受影响，回滚只在需要放出受限账号写权限时才做）。
--
-- 幂等机制（为什么不用 IF NOT EXISTS）
-- -----------------------------------
--   `DEFINE TABLE IF NOT EXISTS … PERMISSIONS …` 在表已存在时**整条跳过**，
--   旧权限（NONE）会原样留着——那不是幂等，是"什么都没发生"。
--   这里用 `DEFINE TABLE OVERWRITE`：无论表存在与否，都把定义覆盖成下面写的
--   这一份，重复执行结果相同，第二遍、第三遍都不报错。
--
--   代价（已用测试锁定）：OVERWRITE 是**整条重写表定义**，未写出的属性会回到
--   默认值。所以下面为每张表显式重复了它当前的模式（question/exam_paper/
--   用户表 = SCHEMAFULL → TYPE NORMAL；meta = SCHEMALESS → TYPE ANY），
--   权限之外与当前线上定义保持一致。**以后若给这些表加 COMMENT / CHANGEFEED /
--   改 TYPE，必须同步更新本文件**，否则下一次跑 0003 会把它悄悄抹掉。
--
-- 方言备注（4.0.1）
-- -----------------
--   · 语法：`PERMISSIONS FOR select FULL, FOR create, update, delete NONE`
--     （`FOR a, b NONE` 把多条子句合并写是合法的，INFO FOR DB 也按这个形式
--     回显，所以本文件与该形式字节一致）。
--   · 全部放开写 `PERMISSIONS FULL`，全部关闭写 `PERMISSIONS NONE`。
-- ============================================================

-- ------------------------------------------------------------
-- 内容表：只读（导入器以 root 写，客户端只读）
-- ------------------------------------------------------------
DEFINE TABLE OVERWRITE question SCHEMAFULL
  PERMISSIONS FOR select FULL, FOR create, update, delete NONE;

DEFINE TABLE OVERWRITE exam_paper SCHEMAFULL
  PERMISSIONS FOR select FULL, FOR create, update, delete NONE;

-- ------------------------------------------------------------
-- 元数据表：只读（schema_version 由迁移 runner 以 root 写）
-- ------------------------------------------------------------
DEFINE TABLE OVERWRITE meta SCHEMALESS
  PERMISSIONS FOR select FULL, FOR create, update, delete NONE;

-- ------------------------------------------------------------
-- 用户数据表：读写
-- ------------------------------------------------------------
DEFINE TABLE OVERWRITE practice_session SCHEMAFULL PERMISSIONS FULL;
DEFINE TABLE OVERWRITE attempt SCHEMAFULL PERMISSIONS FULL;
DEFINE TABLE OVERWRITE review_item SCHEMAFULL PERMISSIONS FULL;
DEFINE TABLE OVERWRITE note SCHEMAFULL PERMISSIONS FULL;
DEFINE TABLE OVERWRITE sync_device SCHEMAFULL PERMISSIONS FULL;
DEFINE TABLE OVERWRITE sync_cursor SCHEMAFULL PERMISSIONS FULL;
