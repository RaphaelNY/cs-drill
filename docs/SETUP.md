# 建库与初始化

本项目的数据库是普通 SurrealDB 实例：namespace `shuati`、database `main`，schema 由 [`migrations/shuati/`](../migrations/shuati) 里的版本化脚本创建。这里给出从零到能刷的完整路径。

> 两条路径按你的情况选一条。**A 本机单机**最省事；**B 已有实例**适合多设备或 NAS/服务器部署。

## 前置

| 依赖 | 版本 | 用途 |
|---|---|---|
| Rust | stable | 构建 CLI 与导入器 |
| SurrealDB | 4.0.x（4.0.1 实测） | 数据库服务端 / CLI |
| 题库数据 | 可选 | 没有也可先建空库，之后导入 |

数据库的存储引擎用 `surrealkv`（项目导入器写的就是这个格式）。

---

## 路径 A：本机单机

### A1. 导入题库（可选）

导入器写的是**本地嵌入库**（`surrealkv` 目录），不是远端地址：

```bash
cargo run -p importer --release -- \
  --data ../xingcezhenti-md \
  --db   ./data/shuati.db \
  --report ./import-report.md
```

- `--data` 指向题库 Markdown 根目录；格式见 [`crates/importer/tests/fixtures/sample-paper.md`](../crates/importer/tests/fixtures/sample-paper.md)
- 导入器会自动应用 v1 基线 schema（`question` + `meta`），并按内容哈希去重
- 报告里会列出解析失败的卷与疑似重复对，属正常现象
- 没有题库就跳过这一步，后面 `migrate` 会建出空库

### A2. 起服务

```bash
surreal start \
  --user root --pass '<你自己的强口令>' \
  --bind 127.0.0.1:8000 \
  surrealkv://./data/shuati.db
```

两点注意：

1. **同一时刻只能有一个进程打开这个目录。** 导入时先停服务，起服务后不要再跑导入器。
2. 不同 SurrealDB 版本的 `start` 参数略有差异，以 `surreal start --help` 为准。若服务端打不开导入器写出的目录（引擎版本不一致），改用 `surreal export` / `surreal import` 转一次。

### A3. 应用迁移

```bash
export SHUATI_DB_URL=ws://127.0.0.1:8000
export SHUATI_DB_USER=root
export SHUATI_DB_PASS='<同一个口令>'

shuati migrate status   # 只读：看清单与已应用版本
shuati migrate          # 按序应用 0001 → 0004，每个文件一个事务
```

预期 `migrate status` 四条全部「已应用」，且 `meta:schema_version.version = 4`。

迁移必须用 **root** 跑：建表、建索引、`DEFINE ACCESS` 都是 DDL。

### A4. 注册账号

```bash
shuati register
```

交互式收集地址 / namespace / database / access 名 / 用户名 / 口令。**access 名默认 `account`，不是用户名**，直接回车即可。注册成功后凭据写到 `~/.config/shuati/credentials.env`（600）。

验证：

```bash
shuati whoami
shuati stats
```

---

## 路径 B：已有 SurrealDB 实例

### B1. 建 namespace / database

```surql
DEFINE NAMESPACE IF NOT EXISTS shuati;
USE NS shuati;
DEFINE DATABASE IF NOT EXISTS main;
```

### B2. 应用迁移

两种方式，选一种：

**用 CLI（推荐）**

```bash
SHUATI_DB_URL=wss://<你的实例> \
SHUATI_DB_USER=root SHUATI_DB_PASS='<口令>' \
shuati migrate status
SHUATI_DB_URL=wss://<你的实例> \
SHUATI_DB_USER=root SHUATI_DB_PASS='<口令>' \
shuati migrate
```

**用 curl 逐文件应用**

```bash
for f in migrations/shuati/*.surql; do
  echo "== $f"
  curl -sS -u "$SURREAL_USER:$SURREAL_PASS" \
    -H 'Accept: application/json' \
    -H 'surreal-ns: shuati' -H 'surreal-db: main' \
    --data-binary "@$f" "$SURREAL_HTTP/sql"
done
```

响应是逐语句的 JSON 数组，逐条看 `status`，出现 `ERR` 就停下排查，不要「重跑一次看看」。

### B3. 导入题库

导入器只写本地目录，所以要分两步：

```bash
# 1) 先导入到本地临时库
cargo run -p importer --release -- --data ../xingcezhenti-md --db ./tmp/shuati.db

# 2) 导出再导入远端（端点、ns、db 按你的实例填；多数版本需要 --user / --pass）
surreal export --endpoint http://127.0.0.1:8000 --ns shuati --db main ./tmp/dump.surql
surreal import --endpoint https://<你的实例> --ns shuati --db main ./tmp/dump.surql
```

也可以让远端服务直接使用路径 A 的 `surrealkv` 目录，免去搬运。

---

## schema 版本

| 版本 | 文件 | 内容 |
|---|---|---|
| 1 | `0001_baseline.surql` | `meta` / `question` + 3 个索引 |
| 2 | `0002_m2_m3_m4.surql` | `exam_paper` / `practice_session` / `attempt` / `review_item` / `note` / `sync_device` / `sync_cursor` |
| 3 | `0003_permissions.surql` | 9 张表的表级权限画像 |
| 4 | `0004_auth.surql` | `user` 表 + record access `account` + 用户数据按 `owner` 隔离 |

版本号写在 `meta:schema_version`。迁移规则（只增不改、幂等、不删数据）见[迁移说明](../migrations/README.md)。

## 权限画像

| 主体 | 读 `question` | 写用户数据表 | 写 `question` / `meta` | DDL |
|---|---|---|---|---|
| root | ✅ | ✅ | ✅ | ✅ |
| database 用户 `ROLES EDITOR` | ✅ | ✅ | ✅（**被豁免**） | ✅ |
| database 用户 `ROLES VIEWER` | ✅ | ✅ | ❌ | ❌ |
| record access 用户 | ✅ | ✅（仅自己的行） | ❌ | ❌ |

`EDITOR` 会整体绕开表级权限，等于库级 root——**不要给客户端用 EDITOR**。

## 受限账号（可选，推荐）

不想让客户端拿 root 跑日常刷题，就建一个 database 用户：

```surql
DEFINE USER shuati_app ON DATABASE PASSWORD '<强口令>' ROLES VIEWER;
```

然后让 CLI 用它：

```bash
export SHUATI_DB_AUTH=database   # 必须；database 账号只能走 WebSocket signin
```

三件事缺一不可：**`ROLES VIEWER`** + **已应用 `0003`** + **`SHUATI_DB_AUTH=database`**。少任何一条都会表现为「能连上但读不到题库」或「认证失败」。

`register` / `migrate` / `retag` / `papers build` 这类写内容或 DDL 的操作仍需 root。

## 验证清单

```bash
shuati migrate status        # 四条已应用，version 4
shuati whoami                # 连的库、账号、认证方式、凭据来源
shuati modules               # 六个模块与题量（空库则为 0）
shuati stats                 # 面板能出，不报错
shuati register              # 新用户能注册（record access 生效）
```

用受限账号时再补一条：`practice` 能答题并落库，且另一个账号看不到你的作答。

## 排错

| 现象 | 原因 / 处理 |
|---|---|
| `缺少必填环境变量: SHUATI_DB_USER` | 没 `login` 也没设环境变量；跑 `login` 或导出变量 |
| `认证失败` | 账号口令错；或受限账号忘了 `SHUATI_DB_AUTH=database` |
| `The access method does not exist` | access 名填成了用户名；回车用默认 `account` |
| `record 账号登录失败` | 用户没注册，或 `0004` 没应用 |
| 读不到 `question`（0 题） | 题库没导入；或账号是 VIEWER 但 `0003` 未应用 |
| `problem with authentication`（HTTP） | database 账号只能走 WebSocket，别用 curl Basic |
| 服务起不来 / 目录被锁 | 导入器与 `surreal start` 同时打开了同一个 `surrealkv` 目录 |

## 备份

停服务后直接复制 `surrealkv` 目录，或用 `surreal export` 导出 `.surql`。备份文件含题库与个人作答数据，**不要提交进 git**。
