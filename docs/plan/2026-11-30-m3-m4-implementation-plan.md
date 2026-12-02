# M3 + M4 实施计划（复习调度 / 套卷 / 同步）

- 日期：2026-11-30
- 状态：实施中（Lead: Fairy；三模块并行，写域互斥）
- 上游：[一期 CLI 设计](2026-11-30-cli-phase1-design.md)、[M2/M3/M4 schema v2](2026-11-27-shuati-m2-m4-schema.md)
- 基线：M2（模块练习 / 判分 / 错题入本 / 只读复习列表 / 统计）已完成，`cargo test -p shuati-cli` 18 项全绿，远端库 `question` 28,665 条、其余用户表 0 条

## 1. 范围

| 里程碑 | 本期内容 | 不做 |
|---|---|---|
| M3 复习调度 | again/hard/good/easy 四档更新的 SM-2 状态机、`review` 交互流程、练习答题自动评分接入 | 复习日历/热力图、跨题库的提前复习（advance）、暂停/恢复的专门命令 |
| M4 套卷 | 从 `question.sources` 聚合成 `exam_paper`、卷列表、套卷答题（计时/逐题/交卷报告）、断点续刷 | 交卷后的"试卷讲解"重排、错题按卷聚合视图、导出 PDF |
| M4 同步 | 设备登记、每设备每资源游标、跨设备增量报告、用户数据完整性体检 | 离线优先（本地嵌入库 + push/pull 合并）、服务端授时、墓碑 |

Tauri 服务化（`ServiceRegistry` 等）代码继续保留不动，一期 CLI 不依赖。

## 2. M3：SM-2 四档调度

### 2.1 状态与不变式

- 一题一条 `review_item`，id 由 question key 派生：`review_item:⟨question key⟩`（`question:abc` → key `abc`）。确定性 id 是同步与幂等的基础：两端各建一条会撞成同一条，不会出现重复调度项。
- `ease` 初始 2.5，钳在 `[1.3, 3.0]`；`interval_days` 上限 365。
- 不物理删除：毕业 → `state='graduated'`；暂停 → `state='suspended'`。

### 2.2 档位规则（产品决定）

| 档位 | ease | repetitions | lapses | learning 阶段（prev < 1 天） | review 阶段（prev ≥ 1 天） |
|---|---|---|---|---|---|
| `again` | −0.20 | = 0 | +1 | 10 分钟 | 10 分钟 |
| `hard` | −0.15 | +1 | — | `max(prev, 10 分钟)`（停在 10 分钟） | `max(1.0, prev×1.2)` 天 |
| `good` | 不变 | +1 | — | **1 天**（毕业出学习期） | `prev×ease` |
| `easy` | +0.15 | +1 | — | **2 天** | `prev×ease×1.35` |

**为什么要分阶段**：远端冒烟暴露过一次真实缺陷——遗忘（again → 10 分钟）后答对取 good，走 `prev×ease` 的乘法分支只得到 23 分钟，于是 10min→23min→53min→2h→4.6h→10.6h 要连对六次才回到「天」级别，复习队列会把人钉在分钟量级反复轰炸。学习阶段必须用毕业间隔跳出去，复习阶段才做乘法增长。

- state 判定：`again` → `learning`；其余 → `interval ≥ 60 天 且 repetitions ≥ 5` → `graduated`；`interval ≥ 1 天` → `review`；否则 `learning`。
- `wrong_count`（错题本口径，答错就 +1）与 `lapses`（SM-2 遗忘次数）是两个字段，不要混用。
- 排程是纯函数：`schedule(prev, grade) -> ReviewState`，不读时钟，`due_in_secs` 相对"现在"表示，便于单测穷举。

### 2.3 与练习模式的关系

- 练习模式（M2 已实现）答完即自动评分：对 → `good`，错 → `again`（`wrong_count` +1）。M2 里 `mark_wrong` 的"ease 重置为 2.5、interval 恒为 1 天"是占位实现，本期由 `review::on_practice_answer` 取代。
- 套卷模式只把**答错**的题送进复习调度（`again`），答对不写 `review_item`：考场节奏下的连对不代表长期记忆，130 题全量灌入会把复习队列淹掉。这是刻意的非对称，不是遗漏。
- 复习模式是唯一可以给 `hard`/`easy` 的场景：先判分，再让人用一行反馈覆盖默认建议。

### 2.4 `review` 流程

```
到期复习 12 题（共 12 题到期）
[1/12] 数量关系 · 单选 · 已到期 · ease 2.5 · 连对 3
<题干>
  A. …
你的答案（字母，s 跳过，q 退出）> b
回答错误。你选：14；正确：18
解析：…
反馈 [a]gain / [h]ard / [g]ood / [e]asy（回车默认 again）> 
下次复习：10 分钟（2026-12-01 09:12）
```

- `s` 跳过：不写 attempt、不动调度（跳过 ≠ 遗忘），只推进队列。
- `q` 退出：会话置 `abandoned`，已判分的题照常落库。
- 每题写 `attempt(mode='review', review_grade=…)`，会话 `practice_session(mode='review', order_mode='sequential')`。

## 3. M4a：套卷

### 3.1 从题库生成（`papers build`）

- 一次取 `SELECT id, module, sources FROM question`，本地按 `(year, region, paper)` 聚合：**515 份卷、58,886 条卷内题目引用、11 个年份桶（2026–2016）、每卷 20–144 题**，一题可属多卷（8,477 题有多个来源）。卷内 `seq` 有重复的卷达 514 份，所以同 `seq` 必须按 question key 兜底排序。
- 卷内题序：`seq` 升序，同 `seq` 按 question key 字典序（材料分析题的兄弟题共用 seq 区间，必须稳定排序，否则同卷两次生成的题序会漂）。
- `exam_paper` 记录 id 由 `content_hash = fnv1a64_hex(year|region|title|题 key 序列)` 派生（`type::thing('exam_paper', hash)`），`UPSERT` 保证重复执行幂等，`content_hash` 同时写进字段并受唯一索引保护。
- `modules` = 卷内出现的模块（首次出现顺序去重）；`module` 字段留空（整卷多模块）；`duration_min = round(题量 × 120/130)` 钳在 `[60, 180]`（行测 130 题 / 120 分钟为锚点）。
- 生成是内容动作，不进同步：`exam_paper` 不属于用户数据。

### 3.2 套卷答题（`paper <序号|关键词>`）

- 会话 `practice_session(mode='paper', paper=<exam_paper>, order_mode='sequential', weighted=false)`，`cursor` **每题落库**，这是断点续刷的唯一依据。
- `elapsed_ms` 是**各题作答耗时之和**（跨续刷保留），不是 `now - started_at`：隔天续刷时后者会算出十几个小时，「比建议时长快/慢」就失去意义。逐题显示 `已用 05:31 / 建议 120 分钟`；交卷打印逐模块报告（模块 | 题量 | 已答 | 对 | 正确率）+ 总计 + 与建议时长的快慢对比。
- `q` 退出：会话保持 `active`（可续），提示 `resume`；显式放弃用 `resume <序号> drop`。
- 模块统计不用跨表 `GROUP BY`（4.0.1 方言下 `question.module` 聚合不稳）：先取会话的 attempt（`question, correct`），再按 id 批量取 `module`，本地聚合。

### 3.3 断点续刷（`resume`）

- 列 `practice_session WHERE status='active'`（倒序 20 条），显示卷名 / 进度 / 已用。
- 续刷从 `cursor` 起，累计计数从 attempt 表重算（快照里的题目可能已变，信任落库的作答）。
- 会话快照里的题目 id 加载不到时跳过并推进 cursor（题库只读，属防御性代码）。

## 4. M4b：同步（已收敛为"记账 + 体检"，不是复制器）

单用户、多设备、共用一个远端库，因此不存在客户端之间的离线合并：

- `review_item` / `note`：确定性 id，两端同题必撞同一条记录；
- `attempt`：append-only；
- `practice_session`：`updated_at` 后写胜出（LWW），同值用 `device_id` 字典序兜底。

因此 `sync` 的职责是：

1. **设备登记**：`sync_device:⟨device_id⟩`，记 `device_name`/`platform`/`app_version`/`last_seen_at`。
2. **游标记账**：`sync_cursor:⟨device⟩__⟨resource⟩`，四个资源 `practice_session` / `attempt` / `review_item` / `note`；`last_pulled_at` 在 `sync` 走完增量报告后推进到 now。
3. **增量报告**：`updated_at > last_pulled_at AND device_id != 本机` → "自上次同步以来，其他设备新增 N 条 attempt"；首次同步把存量记为基线，不做行数爆炸的初始拉取。
4. **完整性体检**：重复 `review_item`/`note`（唯一索引下应恒为 0）、`active` 会话数、超过 7 天没动静的 `active` 会话（提示 `resume`）、无会话的 attempt（信息项）。

**推迟**：真正的离线优先（本地嵌入库 + 双向 push/pull + 冲突合并 UI）与跨端删除/墓碑，等桌面端复活时再议。

## 5. 命令面（新增/变化）

| 命令 | 状态 | 说明 |
|---|---|---|
| `stats` | 增强 | 增加"今日到期复习 N 题" |
| `practice <模块> [N]` | 不变 | 判分后自动进 SM-2（对→good，错→again） |
| `wrong [N]` | 不变 | 错题本仍按 `wrong_count` |
| `review [N]` | **重写** | 从只读列表升级为四档反馈调度，默认 20 题 |
| `papers [关键词]` / `papers build` | 新增 | 卷列表 / 从题库生成卷 |
| `paper <序号\|关键词>` | 新增 | 套卷答题（计时 + 逐题 + 交卷报告） |
| `resume [序号]` / `resume <序号> drop` | 新增 | 断点续刷 / 放弃会话 |
| `sync [devices\|status]` | 新增 | 设备登记 + 增量报告 + 体检（默认推进游标） |

## 6. 模块与写域

| 文件 | 负责 | 内容 |
|---|---|---|
| `src/review.rs` | m3-review | 四档状态机（纯函数）+ `review_item` 写库 + `review` 流程 |
| `src/paper.rs` | m4-paper | 卷聚合与生成 + 套卷流程 + 续刷流程 |
| `src/sync.rs` | m4-sync | 设备/游标/增量/体检 + `sync` 流程 |
| `src/ui.rs` | Lead | 题面/选项/判分反馈共用展示（已落地） |
| `src/db.rs` | Lead | `Db::client()` 开给功能模块（已落地）+ 移除 M2 的 `mark_wrong` |
| `src/main.rs` / `src/lib.rs` | Lead | 命令分发与模块注册 |

并行实施规则：一人一文件，只读引用别人的文件，集成由 Lead 收口。

## 6.5 远端 SurrealDB 4.0.1 方言事实（本期实测）

| 写法 | 结果 | 正确写法 |
|---|---|---|
| `type::thing('review_item', $key)` | `Parse error: Invalid function/constant path, did you maybe mean type::record` | `type::record(...)` |
| `SET created_at ??= time::now()` | `Parse error: Unexpected token '?'`（4.0.1 的赋值算子只有 `=` `+=` `-=` `+?=`） | `created_at = created_at ?? time::now()` |
| `.bind(("session", …))` | `'session' is a protected variable and cannot be set` | 用 `$s` / `$session_id` |

**由此揪出 M2 的潜伏 bug**：`db.rs::mark_wrong` 同时用了 `type::thing` 和 `??=`，一旦练习答错就在远端报解析错误——M2 的「真实库冒烟」当时因为缺凭据没跑，所以一直没暴露。本期已删除该方法，改由 `review::on_practice_answer` 统一写调度。

## 7. 验收

1. `cargo test -p shuati-cli` 全绿（现有 24 项 + 三模块新增单测）。
2. `cargo check` / `cargo clippy -p shuati-cli` 无新增 warning。
3. **远端库冒烟（写完即清理）**：`papers build` 生成 515 卷 → `papers` 有输出 → `paper <n>` 答 2 题 → `q` 后 `resume` 能续 → `review` 对一道错过的题给四档反馈 → `sync` 输出设备与增量 → 删除本次冒烟产生的 `attempt` / `practice_session` / `review_item` / `exam_paper` / `sync_*` 记录，复核计数归零。
4. 冒烟数据以 `device_id='fairy-smoke'` 标记，便于清理与自证。

## 7.5 验收记录（2026-11-30 实测，远端库）

| 项 | 结果 |
|---|---|
| `cargo test -p shuati-cli` | **79 项全绿**（M2 基线 24 → 79；含嵌入式 SurrealDB 4.0.1 集成测试，无需凭据） |
| `cargo clippy -p shuati-cli --all-targets` | 0 告警 |
| `papers build` | 生成 **515 卷 / 58,886 条题目引用 / 11 个年份桶**，重复执行幂等（upsert 前后各 515） |
| `paper 1` + `q` + `resume 1` | 129 题套卷答 1 题后保存进度（`status=active, cursor=1`），`resume` 列进度 1/129 |
| 20 题小卷整卷交卷 | `status=finished`、20 条 `attempt`、逐模块报告（4/4/3/3/6=20）与用时对比正常 |
| 套卷答错 | 只把错题送进 `review_item`（again、10 分钟、ease 2.3、`wrong_count=1`），答对不写 |
| `review` 四档 | 判分 → 建议档 → 回车取默认 → `下次复习`；答错覆盖 `g` 后落库为 **1.0 天 / state=review** |
| `resume <n> drop` | 会话置 `abandoned`，不再出现在续刷列表 |
| `sync` / `sync devices` / `sync status` | 设备登记、四资源游标推进、增量报告、体检合计正常 |
| 清理 | 冒烟数据（`device_id='fairy-smoke'`）全部删除：attempt / session / review_item / sync_* 归 0；**保留 515 份 `exam_paper`**（这是从题库派生的真实内容，不是测试垃圾） |

**期间发现并修复的真实缺陷**：遗忘后（again → 10 分钟）答对取 good 时，`prev×ease` 只算出 23 分钟，导致要连对六次才回到「天」级别。现按学习/复习两阶段分开算间隔（见 §2.2），远端复测 10 分钟 → good 直接 1 天。

## 7.6 两项形态决策（2026-11-30，用户拍板）

| 事项 | 决定 | 含义 |
|---|---|---|
| Tauri 服务化（ServiceRegistry 等） | **pending，后续再说** | 代码保留不删、不参与构建；一期继续以纯 CLI 为唯一形态 |
| 离线优先同步（本地嵌入库 + push/pull 合并） | **本期不做** | `sync` 只做设备登记 + 游标 + 增量报告 + 体检；冲突由确定性 id / append-only / LWW 在单库层面消化 |

剩余工作（收藏与笔记、检索、统计、迁移 runner、权限、重复题合并）另立计划：
[一期剩余工作实施计划](2026-11-30-phase2-remaining-plan.md)。

## 8. 推迟项（承接 11-27 文档第 9 节）

1. `0001_baseline.surql` 抽取与迁移 runner
2. 受限用户与表级权限（当前全部 `PERMISSIONS NONE`，只有 root 可写）
3. 统计物化（`daily_stat` 视图）、题干全文检索、标签索引
4. 套卷的 `dup_candidates` 合并与引用改写（题库仍只读）
5. 离线优先同步
6. Tauri 服务化是否复活
