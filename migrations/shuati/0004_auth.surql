-- ============================================================
-- 0004_auth.surql
-- namespace: shuati   database: main
-- 版本: 4
-- 覆盖: 多用户（record access 注册/登录）+ 用户数据按 owner 隔离
-- 原则: 只增不改；内容表（question / exam_paper / meta）保持只读；
--       用户数据表加 owner 字段，权限从"任何已认证账号可读写"收紧为"只能碰自己的行"
-- ============================================================
--
-- 为什么需要这一版
-- ----------------
-- 0003 给 9 张表定了权限画像，但用户数据表是 `PERMISSIONS FULL`：
-- 任何能登录库的账号都能读写**所有人**的作答、复习、笔记。多用户必须按行隔离，
-- 而 SurrealDB 的按行隔离要配合 record access（`$auth.id`）才有意义。
--
-- 模型
-- ----
--   user        一行一个用户：username（唯一）+ argon2 口令哈希
--   account     `DEFINE ACCESS … TYPE RECORD`：SIGNUP 建用户、SIGNIN 校验口令
--   owner       用户数据表上的字段（option<record<user>>）：谁的数据
--   权限        `WHERE owner = $auth.id` —— record 用户只能看见/改自己的行；
--               root 绕过表权限（`$auth` 为空，新建行的 owner 落成 NONE，属管理员数据）
--
-- 表级权限（9 张 + user）
-- ----------------------
--   question / exam_paper / meta   已认证可读、不可写（0003 的画像，保持）
--   practice_session / attempt /
--   review_item / note /
--   sync_device / sync_cursor      **只能操作 owner = $auth.id 的行**
--   user                           PERMISSIONS NONE（只有 root 与 SIGNIN/SIGNUP 子句能碰；
--                                  口令哈希不能给任何普通账号读）
--
-- 幂等
-- ----
--   表用 `DEFINE TABLE OVERWRITE`（重复执行 = 同一状态）；字段/索引用 IF NOT EXISTS；
--   access 用 `DEFINE ACCESS OVERWRITE`（换口令规则时同样这条语句）。
--
-- 注意
-- ----
--   1. OVERWRITE 会整条重写表定义，所以每张表都显式重复了 `SCHEMAFULL`
--      （漏写会把强 schema 降级成 SCHEMALESS，这是 0003 踩过的坑）。
--   2. 本迁移之前的旧行没有 owner，对 record 用户不可见（root 仍可见）。
--      当前库用户数据表为空，无需回填；若将来有存量，需要按人手工补 owner。
--   3. 应用顺序：先由 root 跑迁移（`shuati migrate`），再用 `shuati register` 注册用户。
-- ============================================================

-- ------------------------------------------------------------
-- 用户表（口令只存 argon2 哈希）
-- ------------------------------------------------------------
DEFINE TABLE IF NOT EXISTS user SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD IF NOT EXISTS username     ON user TYPE string;
DEFINE FIELD IF NOT EXISTS pass         ON user TYPE string;
DEFINE FIELD IF NOT EXISTS display_name ON user TYPE option<string>;
DEFINE FIELD IF NOT EXISTS created_at   ON user TYPE datetime;
DEFINE FIELD IF NOT EXISTS updated_at   ON user TYPE datetime;
DEFINE INDEX IF NOT EXISTS idx_user_username ON user FIELDS username UNIQUE;

-- ------------------------------------------------------------
-- 注册 / 登录：record access（一个访问方法，名为 account）
-- ------------------------------------------------------------
DEFINE ACCESS OVERWRITE account ON DATABASE TYPE RECORD
  SIGNUP (
    CREATE user SET
      username = $username,
      pass = crypto::argon2::generate($password),
      display_name = $display_name,
      created_at = time::now(),
      updated_at = time::now()
  )
  SIGNIN (
    SELECT * FROM user
    WHERE username = $username
      AND crypto::argon2::compare(pass, $password)
  );

-- ------------------------------------------------------------
-- 用户数据的归属字段（option：root 写的历史/管理数据可以没有 owner）
-- ------------------------------------------------------------
DEFINE FIELD IF NOT EXISTS owner ON practice_session TYPE option<record<user>>;
DEFINE FIELD IF NOT EXISTS owner ON attempt          TYPE option<record<user>>;
DEFINE FIELD IF NOT EXISTS owner ON review_item   TYPE option<record<user>>;
DEFINE FIELD IF NOT EXISTS owner ON note          TYPE option<record<user>>;
DEFINE FIELD IF NOT EXISTS owner ON sync_device   TYPE option<record<user>>;
-- 记录 id 里带了 owner 前缀（同一台机器多用户各记各的），原始设备名单独存
DEFINE FIELD IF NOT EXISTS device_id ON sync_device TYPE option<string>;
DEFINE FIELD IF NOT EXISTS owner ON sync_cursor   TYPE option<record<user>>;

-- ------------------------------------------------------------
-- 按 owner 隔离的权限（record 用户只能看见/改自己的行）
-- ------------------------------------------------------------
DEFINE TABLE OVERWRITE practice_session SCHEMAFULL
  PERMISSIONS FOR select, create, update, delete WHERE owner = $auth.id;
DEFINE TABLE OVERWRITE attempt SCHEMAFULL
  PERMISSIONS FOR select, create, update, delete WHERE owner = $auth.id;
DEFINE TABLE OVERWRITE review_item SCHEMAFULL
  PERMISSIONS FOR select, create, update, delete WHERE owner = $auth.id;
DEFINE TABLE OVERWRITE note SCHEMAFULL
  PERMISSIONS FOR select, create, update, delete WHERE owner = $auth.id;
DEFINE TABLE OVERWRITE sync_device SCHEMAFULL
  PERMISSIONS FOR select, create, update, delete WHERE owner = $auth.id;
DEFINE TABLE OVERWRITE sync_cursor SCHEMAFULL
  PERMISSIONS FOR select, create, update, delete WHERE owner = $auth.id;

-- 内容表与元数据表：任何已认证账号可读、不可写（重申 0003 的画像）
DEFINE TABLE OVERWRITE question SCHEMAFULL
  PERMISSIONS FOR select FULL, FOR create, update, delete NONE;
DEFINE TABLE OVERWRITE exam_paper SCHEMAFULL
  PERMISSIONS FOR select FULL, FOR create, update, delete NONE;
DEFINE TABLE OVERWRITE meta SCHEMALESS
  PERMISSIONS FOR select FULL, FOR create, update, delete NONE;

-- 用户表只对 root 开放（口令哈希不能外泄）；SIGNUP / SIGNIN 子句不受表权限限制
DEFINE TABLE OVERWRITE user SCHEMAFULL PERMISSIONS NONE;
