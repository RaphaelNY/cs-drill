-- ============================================================
-- 0001_baseline.surql
-- namespace: shuati   database: main
-- 版本: 1（v1 基线，M0/M1）
-- 覆盖: meta / question 两张表 + question 的 20 个字段 + 三个索引
--       （idx_question_hash 唯一、idx_question_module、idx_question_weight）
-- 原则: 只增不改；全部 DEFINE ... IF NOT EXISTS，重复执行不报错、不覆盖、不动数据
-- ============================================================
--
-- 来源：本文件原先内嵌在 crates/shuati-core/src/db.rs 的 `MIGRATIONS` 常量里，
-- 为了让 schema 只有一份真源、能与其他版本一起被迁移 runner 按序执行而抽出。
-- 现在 db.rs 用 include_str! 直接引用本文件，不要再往代码里写 DDL。
--
-- 版本号：本文件**不写** meta:schema_version。版本推进由迁移 runner 在
-- 每个文件的事务里统一 UPSERT（见 crates/shuati-cli/src/migrate.rs）；
-- v1 若在这里自己写一次，0002 的版本推进逻辑就得处理两种写法。
--
-- 以后所有建表都在本目录：新版本另开 NNNN_<name>.surql，只增不改本文件。

-- ------------------------------------------------------------
-- 元数据表（schema version、其他 app 级记录）
-- ------------------------------------------------------------
DEFINE TABLE IF NOT EXISTS meta SCHEMALESS;

-- ------------------------------------------------------------
-- 题库：内容表，只读，迁移不得改写其数据
-- ------------------------------------------------------------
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

-- ------------------------------------------------------------
-- 索引：hash 唯一（导入去重）、module 与 weight 供抽题/统计
-- ------------------------------------------------------------
DEFINE INDEX IF NOT EXISTS idx_question_hash ON question FIELDS hash UNIQUE;
DEFINE INDEX IF NOT EXISTS idx_question_module ON question FIELDS module;
DEFINE INDEX IF NOT EXISTS idx_question_weight ON question FIELDS weight;
