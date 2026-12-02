# 数据库迁移脚本

SurrealDB schema 的版本化迁移，按 namespace 分目录、按编号顺序执行。从零建库见 [docs/SETUP.md](../docs/SETUP.md)。

## 目录约定

```
migrations/
└── shuati/
    ├── 0001_baseline.surql       # v1：meta + question + 索引
    ├── 0002_m2_m3_m4.surql       # v2：套卷、会话、作答、复习、笔记、设备
    ├── 0003_permissions.surql    # v3：9 张表的表级权限画像
    └── 0004_auth.surql           # v4：user 表 + record access + owner 隔离
```

- 文件名：`NNNN_<name>.surql`，四位递增，执行顺序 = 文件名排序
- 一个文件对应一个版本；版本号与文件名前缀一致
- 每个 namespace 独立版本线（当前只有 `shuati`）

## 版本现状

| 版本 | 内容 |
|---|---|
| 1 | `meta` / `question` 两张表与三个索引；基线，`Question` 的 20 个字段 |
| 2 | `exam_paper` / `practice_session` / `attempt` / `review_item` / `note` / `sync_device` / `sync_cursor` |
| 3 | 9 张表的表级权限：内容表只读、用户数据表可写；受限账号必须用 `ROLES VIEWER`（`EDITOR` 被整体豁免，表级权限对它无效） |
| 4 | `user` 表（argon2 口令哈希）+ `DEFINE ACCESS account TYPE RECORD` + 用户数据表按 `owner = $auth.id` 隔离 |

版本记录在 `meta:schema_version`：

```surql
{ app: 'shuati', version: 4, updated_at: ... }
```

## 迁移 runner

```bash
shuati migrate status   # 只读：列出全部迁移与已应用 / 待应用
shuati migrate          # 按版本升序应用待应用迁移（幂等）
```

- 只应用 `version > meta:schema_version.version` 的版本
- 每个文件在**单独事务**里执行（DDL + 版本推进同进同退），失败回滚且版本不前进
- 迁移文件用 `include_str!` 编译进二进制：schema 与代码同版本，运行时不依赖 cwd 布局
- 迁移需要 root（DDL 权限）

新增迁移三步：放文件 → 在 `crates/shuati-cli/src/migrate.rs` 的 `MIGRATIONS` 里追加一行（保持升序）→ `migrate status` 复核后 `migrate`。

## 规则

1. **只增不改**：新字段用 `DEFINE FIELD IF NOT EXISTS`；改类型 / 删字段必须新开版本并写清原因
2. **幂等**：`DEFINE TABLE/FIELD/INDEX` 带 `IF NOT EXISTS`；重复执行不报错
3. **不删数据**：迁移文件里不出现 `DELETE` / `REMOVE TABLE`（回滚另开 down 文件，人工执行）
4. **不写秘密**：不放密码、token、私有地址；连接信息从环境读取
5. **先验后上**：先在 scratch 库（如 `shuati/_schema_check`）应用 + 冒烟，再应用到主库
6. **不动题库**：`question` 是只读内容，迁移不得改写其数据

## 手工应用

```bash
set -a; . ~/.config/surrealdb/shuati.env; set +a   # SURREAL_USER / SURREAL_PASS / SURREAL_HTTP

for f in migrations/shuati/*.surql; do
  curl -sS -u "$SURREAL_USER:$SURREAL_PASS" \
    -H 'Accept: application/json' \
    -H 'surreal-ns: shuati' -H 'surreal-db: main' \
    --data-binary "@$f" "$SURREAL_HTTP/sql"
done
```

响应是逐语句的 JSON 数组；逐条检查 `status`，出现 `ERR` 即停止并排查，不要「重跑一次看看」。

## 验证清单

- `INFO FOR DB`：表数量与预期一致（10 张）
- `SELECT * FROM meta:schema_version`：版本号为 4
- `INFO FOR TABLE question`：字段 / 索引数量符合设计
- 关键查询 `EXPLAIN`：命中预期索引
- 冒烟写入 → 联查 → 清理，确认约束与关联可用

## 回滚

本目录只存正向迁移。回滚需要单独写 down 文件并人工评审：

- 新表可以 `REMOVE TABLE`（先确认无数据或已导出）
- 已有表的新字段不删（删字段会丢数据），用新版本字段替代
- 回滚后同步修正 `meta:schema_version`

## 与代码的关系

`crates/shuati-core/src/db.rs` 用 `include_str!` 内嵌 `0001_baseline.surql`，与迁移文件共用同一份字节，不存在两份 DDL 漂移的问题；其余版本由迁移 runner 按序应用。
