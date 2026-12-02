# 含图标签 / 全随机模式 / 中断处理（M6）

- 日期：2026-11-30
- 状态：已实施并验证（远端库已回填标签）
- 上游：[一期剩余工作实施计划](2026-11-30-phase2-remaining-plan.md)
- 基线：schema version 3（`0003_permissions` 已应用）

## 1. 含图标签（`含图`）

### 为什么需要

题库 28,665 题里 **10,892 题含图（38%）**，终端只能显示 `[图: 路径]` 占位。需要在列表/检索/抽题时能识别并跳过一个"渲染不出来"的题，所以给它一个可检索的标签。

### 口径与真源

- 判定以 `question.images` 是否为空为准，**不看题面里有没有 `<img>`**：实测远端"文本有 `<img>` 但 `images` 为空"的题是 **0 条**（导入时已经把 `<img>` 抽到该字段），反过来有 91 题 `images` 非空而题面没有 `<img>`（图在选项里）。
- 标签值定为 `含图`，常量在 `shuati_core::model::TAG_HAS_IMAGE`，写入逻辑在 `shuati_core::model::ensure_image_tag`（幂等：该加就加、该清就清、其余标签保序）。
- 打标有两条路：
  1. **导入器**（`crates/importer/src/store.rs`）：新建与合并两条写入路径都会补齐标签，以后重新导入不会退化；
  2. **历史数据回填**：`shuati retag`（预览）/ `shuati retag apply`（执行）。

### 为什么不放进迁移

`migrations/README.md` 第 6 条把「迁移不得改写 `question` 数据」定成硬规矩。所以回填做成独立命令：先预览计数、再显式执行、执行后复核。受限账号（`ROLES VIEWER`）对 `question` 没有写权限，SurrealDB 是**静默过滤**而不是报错，所以命令执行后会复核计数，没归零就明确报"没有写权限"，不会假装成功。

### 远端结果（2026-11-30）

```
含图标签回填（预览）：题库 28665 题，其中 images 非空 10892 题
  待加标 10892 题 · 待清标 0 题
已加标 10892 题、清标 0 题；复核通过：待加标 0 / 待清标 0
```

复核：`tags` 含 `含图` 的题 = 10,892；`images` 非空 = 10,892；两侧不一致的题 = **0**。执行耗时 45 s（单条 `UPDATE` 覆盖 10,892 行）。

## 2. 全随机无限刷题（`random`）

```
shuati> random          # 含图题默认跳过，抽到哪算哪，q 结束
shuati> random -i       # 把含图题也纳入
shuati> random -i 50    # 本轮抽到 50 题自动收尾（否则真的无限）
```

- **候选池**：启动时一次取 id（`SELECT VALUE id FROM question WHERE array::len(images) = 0` → 17,773 题；`-i` 则 28,665），本地 Fisher-Yates 洗牌成队列，取尽后重新洗牌——不会在题库走完前重复。
- **会话**：`practice_session(mode='random', title='随机无限', question_count=0, questions=[])`；无限模式没有题目快照，`cursor` 记已出题数，计数每题落库。
- **结束**：`q`、EOF、`count_hint` 到点三条路都写 `status='finished'` + `finished_at` + 计数，并打印 `随机结束：答 N 题 / 对 M / 正确率 / 用时 / 平均每题`。
- 判分与调度与练习一致（对→SM-2 `good`、错→`again` 且 `wrong_count+1`）；`f` 收藏、`n 文本` 记笔记可用。

## 3. 中断处理

### 修复前的问题

三种模式的中断表现不一致，根因是 `stdin.read_line()` 阻塞读 + 默认信号处理：

| 模式 | `q` | EOF（Ctrl-D） | Ctrl-C | `kill -9` |
|---|---|---|---|---|
| practice | ✅ abandoned | ❌ **留在 active、计数不回写** | ❌ 进程直接死，active 僵尸 | ❌ active 僵尸 |
| paper | ✅ active + cursor（可续） | ✅ 保存进度 | ✅ 每题已落库，可续 | ✅ 可续 |
| review | ✅ abandoned | ✅ abandoned | ❌ active 僵尸 | ❌ active 僵尸 |

僵尸会话的后果：`stats` 把未完成会话算进"进行中"、`sync` 体检一直报"进行中会话 N 个"、`resume` 也可能列出根本续不上的会话。

### 现在的机制

1. **读取搬到独立线程 + 主线程 100 ms 轮询**（`src/input.rs`）：Ctrl-C 由 `SIGINT` 处理器置一个原子位，读取端在下一次轮询立刻返回 `Ok(0)`，对流程而言就是 **EOF**。
2. **所有流程的 EOF 分支都等价于 `q`**：practice → `abandoned` + 计数；review → `abandoned` + 计数；paper → 保存 `cursor` 保持 `active`（可续刷）；random → `finished` + 计数。于是"中断"不需要在每条流程里再写一套分支。
3. **两次 Ctrl-C 语义**：第一次优雅收尾并退出（`[中断] 当前会话已收尾，退出。`）；第二次直接 `_exit(130)`，用于"卡住了不想等"，代价是当前会话可能没回写，由第 4 条兜底。
4. **启动兜底**（`db::close_stale_sessions`）：进程启动时把上次遗留的 `active` 会话收尾——
   - 只碰**本设备**（别的设备可能真的在另一台机器上跑着）；
   - 不碰 **paper**（`cursor` 落库即可续刷，收掉等于毁进度）；
   - 只碰闲置超过 **30 分钟**的（避免误伤同时开着的第二个终端）；
   - 计数按 `attempt` **现算**（不信任会话上的旧值），状态记 `abandoned`，并写 `finished_at`；
   - 有收尾时打印一行 `注意：上次有 N 个会话没正常结束，已按 attempt 记录回填计数并标记 abandoned`。

### 远端验证（2026-11-30）

- **Ctrl-C（练习进行中）**：会话 → `abandoned`、`answered_count=0`、`finished_at` 非空；CLI 打印 `练习中断（会话已标记 abandoned）` + `[中断] 当前会话已收尾，退出。`，退出码 0。
- **`kill -9`（练习进行中）**：会话留在 `active`（无 `finished_at`）；把 `updated_at` 回拨 60 分钟后重新启动 CLI，输出 `注意：上次有 1 个会话没正常结束，已按 attempt 记录回填计数并标记 abandoned：- practice · …`，会话变 `abandoned` 且 `finished_at` 非空。

## 4. 顺带修的一件事

练习会话原来没有 `title`（`resume`/收尾提示里显示"未命名"），现在写 `练习 · <模块>`。

## 4.5 追加的三项（同日批准）

- **统计面板加含图分布**：`题库` 段现在多一行 `含图 10,892 题 · 无图 17,773 题（随机模式默认跳过含图，-i 纳入）`；口径与 `retag`/随机模式一致（`array::len(images) > 0`）。
- **练习/随机的过滤旗标**：`practice [模块|all] [N] [--wrong|--new]`、`random [-i] [N] [--wrong|--new]`。
  - `--new` = 没做过的题（`id NOT IN (SELECT VALUE question FROM attempt)`）；
  - `--wrong` = 错题本里的题（`id IN (SELECT VALUE question FROM review_item WHERE wrong_count > 0)`）；
  - `all` / `全部` 表示跨模块；两个过滤互斥（同时给会报用法，不静默挑一个）。
- **检索直接开练**：`drill <关键词> [N]` 复用 `search` 的命中集开一场练习（`mode='practice'`、标题 `练题 · 关键词「…」`），共用同一套答题循环（`run_question_loop`），`f`/`n`/`s`/`q` 与中断行为完全一致。
- 实测（远端）：`practice all 2 --new` 两题皆新题；`random --new 1` 候选 17,770（做完 3 题后）；`random --wrong 1` 候选 4（错题数）；`drill 洲际导弹 2` 开练后 `q` → 会话 `abandoned` 且标题正确；冒烟数据已清理。

## 4.6 终端视觉层（M7）

原来所有输出都是 `writeln!` 裸文本，没有颜色、没有结构。现在加了一层零依赖的展示层（`src/ui.rs`）：

| 组件 | 用处 |
|---|---|
| `rule_line` / `rule` | `── 常识判断 ──── 第 3/10 题 · 已用 00:47 ──`，按终端宽度封顶 78 列 |
| `badge` | `[单选]` / `[多选]` / `[判断]` 分色 |
| `bar` / `bar_tone` | 正确率、模块题量占比；>=80% 绿、>=60% 青、>=40% 黄、其余红 |
| `summary_card` | 回合结束卡片：题量 / 答 / 对 + 正确率条 + 平均每题耗时 |
| `section` | `▎ 题库` 这类区块标题 |
| `paint` + `Tone` | 语义色（Title/Accent/Ok/Bad/Warn/Dim），关闭颜色时原样返回 |
| `terminal_width` | `libc::ioctl(TIOCGWINSZ)`，拿不到就 `COLUMNS`，再不行 80 |

- 颜色开关：`NO_COLOR` / `TERM=dumb` / 非终端自动关；`SHUATI_COLOR=always|never` 强制。
- 测试：14 项（颜色开关、对齐、进度条边界、卡片文案、题面/判分排版）。

### 4.7 追加的三项（M7）

- `stats` 加**近 7 日趋势**火花线 `▁▂▄▆█`（按当日题量相对最大值映射，全 0 不画）。
- 套卷**交卷报告末尾**给一句可照抄的下一步：`薄弱模块 判断推理 最弱（25.0%）→ 建议：practice 判断推理 20 --wrong`（样本 <2 题不评价）。
- `wrong -r`（或 `--redo`）：把错题本直接开练，等价于 `practice all --wrong`，省一次手敲。

## 4.8 工具类输出也接入视觉层（M7）

`modules` / `wrong` / `notes` / `search` / `dups` / `sync` / `migrate` 全部换用同一套组件：

- `modules`：题量占比条 + 下一步提示；
- `wrong`：`✗N` 红色计数 + 分区标题 + `wrong -r` 提示；
- `notes`：`[★]` 收藏态、`[模块]` 暗色、笔记正文缩进；
- `search`：命中序号青色、模块暗色、`选项命中` 标注；
- `dups`：分区标题，引用合计按"0 / >0"着色；被合并者超过 2 条折成 `…+N`（否则 10 条一组会把表格撑成面条）；
- `sync`：`▎ 设备` 分区、`✓ 同步完成`；
- `migrate`：`[已应用]` 绿 / `[待应用]` 黄徽标。

界面输出示例见 README 的终端界面一节。

## 4.9 套卷复盘 + 月度趋势 + tmux 适配（M8）

- **套卷复盘**：交卷后自动打印「错题复盘」（前 6 条）——按模块分组、带卷内题号、
  `你选 X → 正确 Y`、题干摘要；`papers review <序号|关键词>` 可随时回看该卷最近一次交卷的
  完整复盘（题数上限放开）。实现上抽了 `resolve_paper_id`（序号/关键词选卷，`开卷`/`看复盘` 两种提示文案）
  与 `print_wrong_review`（交卷后与回看共用同一段渲染）。
- **月度趋势**：`stats` 新增 `▎ 月度趋势（近 6 个月）`，每月一条柱条 + 题量 + 正确率；
  拉取窗口从 90 天扩到 200 天，窗口统计 / 连续天数 / 月度趋势共用同一份作答数据。
- **tmux 适配**：
  - 宽度**每帧重取**（原实现缓存了一次，分屏 resize 后布局不跟随 —— 这是实测抓到的 bug）；
  - `rule_line` 增加三级降级（标题 → 丢右侧 → 截断），任何宽度都不超宽、不折行；
  - `SHUATI_WIDTH` 显式覆盖宽度；`MIN_WIDTH=24` 作为窄面板下限；
  - 实测（tmux 3.7c）：100 / 50 / 30 列面板下规则行宽度分别为 78 / 50 / ≤30，
    颜色（28 条 SGR）在 tmux 内正常，CJK 模块列在 17 列完全对齐。

## 4.10 错题分布与复盘重练（M9）

- **错题本按模块分布**：`wrong` 与 `stats` 错题本区块都会在有多个模块时画一组条形
  （`ui::bar_list`，按题数降序、同数按模块名码位排序）。`stats` 里数据来自
  `review_item` 与 `question` 的两步法聚合（不跨表 GROUP BY）。
- **复盘里直接重练某一题**：`papers review <卷>` 打印完整复盘后提问
  `重练哪一题？（卷内题号，回车结束；错题号：1,2,3…）`，输入题号即对那道题开一场单题练习
  （`practice_session.mode='practice'`、标题 `重练 · <卷名> #<题号>`），答完照常判分进 SM-2。
- **答题循环抽成 `src/drill.rs`**：练习、`drill` 关键词开练、复盘重练三处共用
  `drill::run_questions`（建会话 + 逐题作答 + `f`/`n`/`s`/`q` + EOF 收尾 + SM-2 + 收尾卡片），
  原来 `main.rs` 里那份只剩一份实现。

## 4.11 月度正确率、错题过滤、整卷重练（M10）

- **月度趋势双条**：每题量条旁边再加一条正确率条（宽终端 ≥60 列时并排；更窄只留题量条、
  正确率降级成文字），并且**只画"有数据的第一月"到今天**（前面空月份不再占版面）。
- **错题按模块过滤**：`wrong <模块|all> [N]`；`wrong -r <模块>` 只重练该模块的错题。
  过滤在内存里做（先多取一些 `review_item` 再按 `question.module` 筛），仍不写跨表 GROUP BY。
- **整卷重练**：`papers review` 的提问支持 `all`（整卷错题一场练完）、`3,7`（挑几题）、
  单个题号；标题不再重复题数，提示里的错题号只列前 8 个（否则 20 题会折行）。

## 4.12 登录认证、模块热力表、使用手册（M11）

- **登录认证**：`login` 交互式收集连接信息 → 真连一次验证 → 落盘
  `~/.config/shuati/credentials.env`（目录 700 / 文件 600，临时文件 + rename）；
  `whoami` 显示身份与凭据来源（环境变量 / 凭据文件）；`logout` 删除。
  优先级：进程环境 > `.env` > 凭据文件。TTY 下密码关 echo，非 TTY 退回普通读入并提示。
  **首次运行没有凭据时不再报错退出**，而是直接进入登录引导（登录成功后继续进 CLI）。
- **模块 × 月份热力表**：`stats` 新增一张表，行是模块、列是月份，格子按题量四档着色
  （`·` 无 / `░▒▓█` 由少到多），标注"最多/无"图例；`max` 为 0 时不除零，窄面板也按 3 列一格对齐。
- **使用手册** `docs/USAGE.md`：五分钟开起来（含登录）、每天怎么用（四种模式/复盘/错题/检索）、
  统计怎么读、多设备与维护、显示与中断、常见问题、数据在哪。CLI 内 `guide` 打印精简版。

## 4.13 多用户与注册（M12）

- **模型**：`user` 表（username 唯一、argon2 哈希、表权限 NONE）+ `DEFINE ACCESS account
  ON DATABASE TYPE RECORD` 的 SIGNUP/SIGNIN；CLI 用 `auth::Record` 登录。
- **隔离**：用户数据 6 张表加 `owner`，权限 `WHERE owner = $auth.id`；确定性 id
  （`review_item`/`note`/`sync_*`）拼 owner 前缀，防止两个用户撞同一条记录。
- **CLI**：`register` / `login`（record）/ `logout` / `whoami`；首次运行没有凭据时进入
  引导（回车 = 登录，`r` = 注册）。凭据文件新增 `SHUATI_DB_ACCESS`。
- **权限分层**：内容表对所有已认证账号只读；写内容/迁移只有 root。实测：record 用户写
  `question` 被拒（返回空），读正常。
- **踩坑记录**：`CREATE` 在权限不满足时**静默返回空数组**（不报错），所以 `db.record_attempt`
  漏了 `owner` 时表现为"练完了但 stats 是 0"；已补上并靠 `check()` + 端到端冒烟兜住。
- **冒烟**：两个临时用户各自练习，root 侧确认 3 条 attempt 分属两个 owner；alice 的 stats
  显示 2 题、bob 显示 0；跑完清理用户与数据，题库 28,665 / 套卷 515 未变。

## 5. 仍未处理（明确记录）

- **SIGTERM / SIGHUP / 断电**：没有信号处理器，等同 `kill -9` 路径，靠启动兜底（30 分钟阈值）。
- **paper 会话永远不被自动收尾**：这是刻意的（可续刷），但意味着长期不用的 paper 会话会一直留在 `resume` 列表里，需要 `resume <n> drop` 手动清。
- **同一终端里跑到一半断网**：DB 写失败会让流程返回错误、REPL 继续（会话状态取决于失败点）；没有重试队列，属已知限制。
