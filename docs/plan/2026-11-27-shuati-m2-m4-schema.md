# 刷题服务 · M2/M3/M4 数据库设计（v2，已应用）

- 日期：2026-11-27
- 状态：**已应用到远端** `shuati/main`（schema version 2）
- 范围：只做数据库；Rust 服务与前端代码后续实现
- 迁移文件：[0002_m2_m3_m4.surql](../../migrations/shuati/0002_m2_m3_m4.surql)
- 基线：v1 = `question` + `meta` + `images` 桶（已在库）

## 1. 设计目标

- 一次把 M2 刷题、M3 复习、M4 套卷与同步需要的表建好，后面写代码不再反复改 schema
- 只增不改：全部 `DEFINE ... IF NOT EXISTS`，不触碰既有 `question` 数据
- 同步友好：用户数据都有 `updated_at` 与 `device_id`，配套设备/游标表
- 不物理删除：错题、笔记、会话状态用字段表达，避免墓碑机制
- 查询路径可验证：关键查询必须命中索引（已用 `EXPLAIN` 核对）

## 2. 表总览

| 表 | 角色 | 数据性质 | 同步 | 当前行数 |
|---|---|---|---|---|
| `exam_paper` | 套卷元数据 + 有序题目引用 | 内容（由题库生成） | 否 | 0 |
| `practice_session` | 一次练习/套卷/复习的上下文与题目队列 | 用户数据 | 是 | 0 |
| `attempt` | 单题作答记录（append-only） | 用户数据 | 是 | 0 |
| `review_item` | 一题一条 SM-2 调度状态 | 用户数据 | 是 | 0 |
| `note` | 一题一条收藏/笔记 | 用户数据 | 是 | 0 |
| `sync_device` | 设备登记 | 本机状态 | 否 | 0 |
| `sync_cursor` | 每设备每资源的同步游标 | 本机状态 | 否 | 0 |
| `meta` | 版本记录（新增 `meta:schema_version`） | 元数据 | 否 | 1 |

`question` 保持 28,665 条不变；`images` 桶保持 39,461 个文件。

## 3. 关系

```
question ──< attempt >── practice_session >── exam_paper
   │                         │                    │
   │                         └─ questions[] 快照   └─ questions[] 顺序
   ├──< review_item  (1:1)
   └──< note         (1:1)

sync_device ──< sync_cursor  (device_id + resource)
```

- `attempt.question` 指向题库；`attempt.session` / `attempt.paper` 可选，兼容"没有会话的单题练习"
- `practice_session.questions` 是**会话题目队列快照**，用于断点续刷；`cursor` 是下一题下标
- `exam_paper.questions` 的顺序即题序；跨模块整卷用 `modules` 数组表达

## 4. 关键字段语义

### exam_paper（内容表，不参与用户数据同步）

| 字段 | 类型 | 说明 |
|---|---|---|
| `title` / `year` / `region` | string / int / string | 卷名与出处 |
| `module` | option\<string\> | 单模块卷的主模块；整卷可空 |
| `modules` | array\<string\> | 单模块 `[x]`，跨模块整卷 `[x,y,...]` |
| `origin` | option\<string\> | 来源（如 `xingcezhenti`） |
| `content_hash` | string | 幂等导入用，唯一索引 |
| `question_count` | int | = `array::len(questions)` |
| `duration_min` | option\<int\> | 建议时长（套卷计时） |
| `questions` | array\<record\<question\>\> | 题库引用，数组顺序=题序 |

### practice_session

| 字段 | 类型 | 说明 |
|---|---|---|
| `mode` | string | `practice` / `paper` / `review` |
| `status` | string | `active` / `finished` / `abandoned` |
| `title` | option\<string\> | 展示名（如"资料分析 · 20 题"） |
| `module` | option\<string\> | 模块练习用 |
| `paper` | option\<record\<exam_paper\>\> | 套卷模式用 |
| `order_mode` | string | `sequential` / `random` / `weakest` / `new` |
| `weighted` | bool | 是否按 `question.weight` 加权抽题 |
| `questions` | array\<record\<question\>\> | 队列快照（断点续刷） |
| `cursor` | int | 下一题下标 |
| `question_count` / `answered_count` / `correct_count` | int | 汇总计数 |
| `started_at` / `finished_at` / `elapsed_ms` | datetime / option\<datetime\> / int | 计时 |
| `device_id` | option\<string\> | 来源设备（同步用） |
| `created_at` / `updated_at` | datetime | 同步冲突依据 |

### attempt（append-only）

| 字段 | 类型 | 说明 |
|---|---|---|
| `question` | record\<question\> | 必填 |
| `session` | option\<record\<practice_session\>\> | 所属会话 |
| `paper` | option\<record\<exam_paper\>\> | 套卷模式冗余，便于按卷统计 |
| `mode` | string | `practice` / `paper` / `review` |
| `seq` | option\<int\> | 会话内题序 |
| `chosen` | array\<string\> | 所选选项 key |
| `correct` | bool | 判分结果 |
| `elapsed_ms` | int | 单题耗时 |
| `review_grade` | option\<string\> | `again` / `hard` / `good` / `easy`（复习模式） |
| `answered_at` | datetime | 作答时间（统计主索引） |
| `device_id` | option\<string\> | 来源设备 |
| `created_at` / `updated_at` | datetime | 同步依据 |

不设唯一约束：同一题可以重复作答，重复记录是复习与统计的输入。

### review_item（一题一条，SM-2）

| 字段 | 类型 | 说明 |
|---|---|---|
| `question` | record\<question\> | **唯一索引** |
| `state` | string | `new` / `learning` / `review` / `graduated` / `suspended` |
| `ease` | float | 初始 2.5，下限 1.3 |
| `interval_days` | float | 当前间隔 |
| `repetitions` | int | 连续成功次数 |
| `lapses` | int | 遗忘次数 |
| `due_at` | datetime | 到期时间（复习队列索引） |
| `last_reviewed_at` / `last_result` | option\<datetime\> / option\<string\> | 最近一次复习 |
| `wrong_count` | int | 累计答错次数（错题本筛选） |
| `device_id` / `created_at` / `updated_at` | | 同步依据 |

不物理删除：毕业 → `state=graduated`；暂停 → `state=suspended`。这样唯一索引与同步都不会出现"删除后重建"的冲突。

### note（一题一条）

| 字段 | 类型 | 说明 |
|---|---|---|
| `question` | record\<question\> | **唯一索引** |
| `favorite` | bool | 收藏 |
| `content` | string | 笔记；清空即 `''`，不删记录 |
| `device_id` / `created_at` / `updated_at` | | 同步依据 |

### sync_device / sync_cursor

- `sync_device`：设备名、平台、版本、最近在线时间；记录 id 建议用设备 UUID
- `sync_cursor`：`device_id + resource` 唯一；记录该设备对某类资源最后一次拉/推的时间
- 这两张表是**本机状态**，不参与跨端合并；每台设备各自维护

## 5. 索引与查询路径（EXPLAIN 已验证）

| 查询 | 命中索引 |
|---|---|
| 到期复习 `WHERE due_at <= now()` | `idx_review_item_due` |
| 复习队列（按状态）`WHERE state = ? AND due_at <= now()` | `idx_review_item_state_due` |
| 某会话的作答 `WHERE session = ?` | `idx_attempt_session` |
| 某题历史 `WHERE question = ? ORDER BY answered_at DESC` | `idx_attempt_question_time`（Backward + limit） |
| 某卷作答 `WHERE paper = ?` | `idx_attempt_paper` |
| 今日统计 `WHERE answered_at >= ?` | `idx_attempt_answered_at` |
| 同步增量 `WHERE updated_at > ?` | 各用户表 `idx_*_updated` |
| 套卷按年/地区 | `idx_exam_paper_year_region` |

常用 SurrealQL（后续服务直接复用）：

```sql
-- 今日到期复习
SELECT * FROM review_item
WHERE state != 'graduated' AND state != 'suspended' AND due_at <= time::now()
ORDER BY due_at;

-- 错题本（按错误次数）
SELECT * FROM review_item WHERE wrong_count > 0 AND state != 'suspended'
ORDER BY wrong_count DESC;

-- 未做过优先抽题（示例：模块内前 20 题）
SELECT * FROM question
WHERE module = $module AND id NOT IN (SELECT VALUE question FROM attempt)
LIMIT 20;

-- 模块正确率（今日）
SELECT question.module AS module, count() AS total, count(correct = true) AS right
FROM attempt WHERE answered_at >= $day_start GROUP BY module;

-- 某卷作答明细
SELECT * FROM attempt WHERE paper = $paper ORDER BY seq;
```

## 6. 同步设计（M4）

- **范围**：`practice_session` / `attempt` / `review_item` / `note`；题库与套卷是内容，不同步
- **冲突**：按 `updated_at` 后写胜出；同值用 `device_id` 字典序兜底（确定性）
- **增量**：每设备每资源一条 `sync_cursor`，拉取 `updated_at > last_pulled_at`，推送后更新 `last_pushed_at`
- **不建墓碑**：
  - `attempt` 只追加，不删
  - `practice_session` 放弃用 `status=abandoned`
  - `review_item` 用 `state` 表达毕业/暂停
  - `note` 清空即 `content=''`
- **ID 约定**（代码实现时遵守）：
  - `review_item` / `note`：由 question 的 key 派生确定性 id（如 `note:⟨question_key⟩`），避免两端离线各建一条后合并冲突
  - `attempt` / `practice_session`：UUIDv7（时间有序）
  - `exam_paper`：`content_hash` 唯一，id 可用 UUIDv7
- **时钟**：`updated_at` 由客户端写入；单用户多设备场景接受轻微时钟漂移，不做服务端授时

## 7. 迁移与版本

- 版本记录：`meta:schema_version` = `{app:'shuati', version:2, updated_at}`，版本号单调递增；历史由 git 保存
- 迁移文件：[migrations/shuati/0002_m2_m3_m4.surql](../../migrations/shuati/0002_m2_m3_m4.surql)
- 基线 v1（`question` / `meta` / 图片桶）目前仍由 `crates/shuati-core/src/db.rs` 的 DEFINE 脚本维护；P0 做迁移 runner 时抽成 `0001_baseline.surql`，本文不重复
- 规范见 [migrations/README.md](../../migrations/README.md)

## 8. 验证记录（2026-11-27）

- 迁移语句最终版 102 条，首轮与重复执行均 0 错误（幂等）
- 应用后 `INFO FOR DB`：9 张表（`question` + `meta` + 7 张新表）、`images` 桶
- `question` 仍为 28,665 条；7 张新表全部 0 条
- 全链路冒烟：设备 → 试卷 → 会话 → 作答 → 复习项 → 笔记 → 同步游标，插入/联查/索引命中均通过，测试数据已清理
- 唯一约束实测：`review_item.question`、`note.question`、`exam_paper.content_hash`、`sync_cursor(device_id,resource)` 均拒绝重复
- 事务回滚可用（`BEGIN` / `CANCEL`），后续批量同步可放心用事务

## 9. 后续与待决

1. `0001_baseline.surql` 抽取（P0 迁移 runner）
2. 权限模型：当前所有表 `PERMISSIONS NONE`，只有 root 可写；P0 引入受限用户后需要补表级权限
3. 统计物化：当前全部现算（28k 题 / 万级作答无压力）；若后续作答量到百万级，再考虑 `daily_stat` 视图
4. 题干全文检索：`question.stem` 目前只有普通索引；需要搜索时加 `DEFINE ANALYZER` + FTS 索引
5. 套卷自动生成：从 `question.sources`（year/region/paper/seq）聚合出 `exam_paper`，由导入器或服务生成
6. 标签体系：`question.tags` 已存在但未建索引；标签筛选功能落地时补
7. 旧题库重复题合并：`dup_candidates` 已有 704 条引用，人工确认后合并会改写 `sources` 与 `weight`，需单独脚本
8. 题库合并/删除的引用处理：`attempt.question`、`review_item.question`、`note.question`、`practice_session.questions`、`exam_paper.questions` 都是 record 引用；未来合并重复题（`dup_candidates` 人工确认）或删题时，必须同步改写这些引用，否则出现断链。题库当前只读，暂不处理
