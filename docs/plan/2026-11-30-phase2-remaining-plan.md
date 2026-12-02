# 一期剩余工作实施计划（收藏笔记 / 检索 / 统计 / 迁移 / 权限 / 重复题合并）

- 日期：2026-11-30
- 状态：实施中（Lead: Fairy；六条工作流，写域互斥）
- 上游：[一期 CLI 设计](2026-11-30-cli-phase1-design.md)、[M3/M4 实施计划](2026-11-30-m3-m4-implementation-plan.md)
- 基线：M0–M4 已完成（`8fda314`），79 项测试全绿、clippy 零告警、远端库 question 28,665 条 / exam_paper 515 份、用户数据表空

## 0. 排除项（用户已拍板）

| 事项 | 决定 |
|---|---|
| Tauri 服务化（ServiceRegistry 等） | **pending，后续再说**（代码保留，不参与构建） |
| 离线优先同步 | **本期不做**（`sync` 只做登记 + 游标 + 增量 + 体检） |
| 统计物化（`daily_stat` 视图） | 规模未到（万级作答现算无压力），推迟 |

## 1. 收藏与笔记（`note`）

- schema 早已就绪（`note` 表，一题一条，`note.question` 唯一索引），但一期没有命令，等于白建。
- 命令：`notes [N]`（有收藏或有笔记）、`fav [N]`（只看收藏）。
- 答题期元命令：在**读答案那一行**支持 `f` 收藏 / `n 文本` 记笔记 / `n` 清空（`笔记 文本` 同义）。被消费后重问同一题，**不推进 cursor、不写 attempt、不动 SM-2**。
- 不物理删除：取消收藏 = `favorite=false`，清空笔记 = `content=''`。
- 确定性 id：`note:⟨db::rid_key(question)⟩`，与 `review_item` 同一套约定。

## 2. 题目检索（`search`）

- `search [-o] <关键词> [N]`：默认扫题干 + 标签；`-o` 追加选项文本。
- **不做全文索引**：实测 4.0.1 上题干扫描 28,665 条约 460 ms，选项扫描约 3.4 s（选项是数组，`array::any` 逐条走）。个人使用半秒可接受，选项扫描让人显式 `-o` 自己决定要不要付。
- 命中处居中截取预览（`match_preview`），`-o` 模式下标注"选项命中"。
- 推迟：`DEFINE ANALYZER` + SEARCH 索引（题库规模或检索频率上来再做）。

## 3. 统计面板（`stats`）

从两行数升级为一块面板：题库规模 + 模块分布、近 24 小时 / 近 7 日题量与正确率、复习面板（到期 / learning / review / graduated / suspended / 平均 ease / 累计答错）、错题本规模、套卷已交卷数与准确率、连续刷题天数。

- 连续天数判据：按**本地时区**把 `attempt.answered_at` 折成日期去重，以"今天或昨天"结尾的连续段。
- 不用跨表 `GROUP BY`（4.0.1 下 `attempt → question.module` 聚合不稳）：先取作答，再按 id 批量补模块，本地聚合。

## 4. 迁移 runner

- 把 v1 基线从 `crates/shuati-core/src/db.rs` 的字符串常量抽成 `migrations/shuati/0001_baseline.surql`，两边都用 `include_str!` 引同一份，**单一真源**。
- runner：`migrate`（应用待应用迁移）、`migrate status`（只读清单）。
- 版本语义：文件名前缀 = 版本号；`meta:schema_version.version` 记当前版本；只应用 `version > current`；每个文件**单独事务**（DDL + 版本推进同进同退），失败回滚且版本不前进；重复执行幂等。
- 内嵌用 `include_str!` 而非运行时读目录：二进制不依赖 cwd 布局，schema 与代码同版本。

## 5. 表级权限与受限用户（只准备，不应用）

- 现状：所有表 `PERMISSIONS NONE`，只有 root 能读写，CLI 用 root 连库。
- `0003_permissions.surql`：内容表（`question` / `exam_paper` / `meta`）对已认证账号**只读**，用户数据表（`practice_session` / `attempt` / `review_item` / `note` / `sync_device` / `sync_cursor`）**可读写**；root 不受影响。
- 受限账号的创建脚本由 CLI 生成 DDL（密码从环境读，不进仓库），切换步骤与回滚方式写进文档。
- **已于 2026-11-30 应用到远端库**（用户明确指示）：迁移 runner 在事务内执行，version 2 → 3；
  应用前快照 9 张表的字段/索引数量，应用后逐项比对**完全一致**，数据量不变。
  受限账号实测：临时 `ROLES VIEWER` 账号下，CLI（`SHUATI_DB_AUTH=database`）能读题库、
  能写 `attempt`/`review_item`，DDL 被拒；测试账号与数据测完即删。

### 5.1 实测推翻了一个前提（重要）

4.0.1 的权限判定是「持有该动作所需角色的系统用户被整体豁免」：

| 账号 | 结果 |
|---|---|
| `DEFINE USER … ON DATABASE … ROLES EDITOR` | **豁免**：能改 `question`、能 `DEFINE TABLE`，等于库级 root；0003 对它零约束 |
| `DEFINE USER … ON DATABASE … ROLES VIEWER` | **不豁免**：逐条吃表级权限——内容表只读、6 张用户数据表可写、DDL 被拒 |
| record access 用户（`DEFINE ACCESS … TYPE RECORD`） | 同样不豁免，是真正的多用户底座 |

结论：受限账号 = **VIEWER** + 0003 + `SHUATI_DB_AUTH=database`，三者缺一不可。命令行为此新增 `SHUATI_DB_AUTH`（`root` 默认 / `database` 走 `signin(Database)`；database 账号走 Root 通道会认证失败）。

### 5.2 明确不做

- 行级 owner 校验（`owner = $auth.id`）：单用户 + 确定性 id，越权风险由「只有你有账号」承担；真要做得先回填 owner 再发账号，顺序反了就是越权窗口。
- `images` 桶的权限收紧（0003 只覆盖表）。
- record access 接入（会改变 CLI 的认证形态，属新功能）。

## 6. 题库重复题合并（dry-run）

- 数据：`question.dup_candidates` 有 704 条引用，组要按**连通分量**算（A→B、B→C 是一组）。
- 工具只出计划：合并组数、可减少条数、保留者/被合并者、合并后的 `sources` / `weight` / `tags`、以及 5 类引用的改写清单（`attempt.question`、`review_item.question`、`note.question`、`practice_session.questions`、`exam_paper.questions`）。
- 保留者规则：`sources` 条数多 → `weight` 高 → id 字典序最小（确定性）。
- 风险：`review_item.question` / `note.question` 有唯一索引，keep 与 drop 都有记录时改写会撞约束，必须先合并状态再删多余项；工具把这类组单独列出。
- **不写数据库**：真正合并是人工确认后的独立动作（当前引用表为空，时机很好）。

## 7. 验收记录（2026-11-30 实测）

| 项 | 结果 |
|---|---|
| `cargo test -p shuati-cli -p shuati-core` | lib **140 passed / 1 ignored**、`tests/perms.rs` **5 passed**、core **6 passed**，0 failed |
| `cargo clippy -p shuati-cli -p shuati-core --all-targets` | **0 告警** |
| 收藏与笔记 | 练习中 `f` → `note.favorite=true`；`n 易错：记「东风」系列` → `content` 落库（10 字）；`notes`/`fav` 列表正常；被消费的行不推进 cursor、不写 attempt |
| 检索 | 远端 `search 洲际导弹 3` → 命中 2 题、约 0.5–2 s（含标签扫描）；`-o` 选项命中标注 |
| 统计面板 | 远端零数据面板七区块齐全、不 panic；14 项单测覆盖 streak/时区/窗口/复习聚合 |
| 迁移 runner | 内嵌 0001/0002/0003；`migrate status` 远端只读显示 `schema version 2 · 共 3 个迁移`；幂等、事务回滚、坏迁移不推版本均有测试 |
| 权限画像 | `0003_permissions` 已准备 + 内嵌 + 独立集成测试 5 项；**未应用到远端**；实测修正了一个前提：4.0.1 的 database editor 账号被整体豁免表级权限 |
| 重复题 dry-run | 远端实测 **98 组 / 259 条记录 / 可减少 161 条**；5 类引用命中 `exam_paper 146` 行（其余为 0）；JSON 落盘 100 KiB；零写库 |
| 冒烟清理 | `device_id='fairy-smoke'` 的 attempt/session/review_item/note/sync_* 全部删除归 0；保留 515 份 `exam_paper` |

## 8. 验收

1. `cargo test -p shuati-cli` 全绿、`cargo clippy -p shuati-cli --all-targets` 零告警。
2. 每个模块的纯逻辑都有单测；DB 行为用 `mem://` + `include_str!` 真实迁移做集成测试（不连远端库）。
3. 远端库只读或受控验证：写入一律 `SHUATI_DEVICE_ID=fairy-smoke`，事后清理；`migrate` 与 `0003_permissions` **不在远端执行**。
4. README 与 `docs/plan` 同步更新；提交进 git。
