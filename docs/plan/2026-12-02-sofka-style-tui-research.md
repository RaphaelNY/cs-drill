# 终端界面改造调研：从「打印式 CLI」到 sofka 式全屏应用

- 日期：2026-12-02
- 状态：**调研完成，待拍板**（不写代码，只给判断依据与落地方案）
- 参考基线：`nklmilojevic/sofka` main `4d3e2a80a624`（官网标注 v0.31.12）、ratatui 0.30.2 / crossterm 0.29.0（crates.io 实查，2026-12-02）
- 证据简报（三份并行调研产物 + 设计稿）：
  - [sofka 设计语言拆解](../research/sofka-design-brief.md) + [4 张真机帧](../research/sofka-refs/)
  - [TUI 技术选型与路线对比](../research/tui-options-brief.md)
  - [shuati-cli 现有实现接缝审计](../research/cli-seams-brief.md)
  - [界面设计稿（4 屏）](../research/mockup/)
- 上游决策：[一期 CLI 设计](2026-11-30-cli-phase1-design.md) §1「纯行式 REPL，不用 raw mode / 方向键 TUI」——本次即对该条的重估

---

## 0. 结论

**能做，而且不用重写那 15.6k 行。**

现在之所以「像终端 CLI」，缺的不是配色，是**渲染模型**：shuati 把一行行字符串**追加**到 stdout，画完就走；sofka 是**每帧重画一块固定布局的缓冲区**。观感（常驻头部、整行高亮的选中态、不闪烁的刷新、底部状态灯）全是这条决定的副产品。

所以要动的是三处，而不是全部：

1. **渲染模型**：追加 → 重绘（引入 ratatui，缓冲区 + 布局矩形）；
2. **视觉 token**：6 档 `Tone` → `palette(12 色) → 语义层`（选中行、数字色、边框聚焦态才做得出来）；
3. **固定框架**：头部（上下文）+ 主体 + 底栏两行（提示 / 状态灯）常驻。

**路线选 B（混合）**：全部子命令分支（20+ 个）原样保留，新增 `shuati tui` 全屏入口，答题页可选进全屏。理由见 §4。

工作量的真实数字：**8–13 人日**，分 5 段；第 1 段（1.5–2 天）结束就能看到「应用感」。

---

## 1. 参考对象是什么

sofka 是 k9s 的 Rust 重写（kube-rs + ratatui）：一屏 Kubernetes 资源表，头部 5 行上下文、主体表格、底部两行提示与状态。它的「设计感」不是美术，是 5 个可拆的机制（详见 [sofka 简报](../research/sofka-design-brief.md)，每条都带源码行号）：

| # | 机制 | 具体做法 | 观感收益 |
|---|---|---|---|
| 1 | 三层纵切 + 圆角框作唯一分隔 | 头部 `Length(7)` / 主体 `Min(3)` / 提示行 `Length(1)` / 状态行 `Length(1)`；框内**不画横线**，表头就是第 0 行 | 版面有边界，不像日志 |
| 2 | palette(25 色位) → 语义层两层 | 业务代码只写 `theme::title()`，永不写颜色名；OSC 11 自动明暗，失败静默回退暗色 | 一处改色，全局一致 |
| 3 | 选中行整行刷底 + 行首 `▌` | `selected_row()` = lavender 底 + base 前景 + bold；另有 tint 档只混底色不盖前景 | 焦点永远明确 |
| 4 | 表头黄不加粗、易变数字固定宽 | 加粗额度留给选中行；`CPU/MEM = Exact(8)`，指标刷新不会让整表回流 | 安定，不抖 |
| 5 | 双行底栏：提示条 + 状态灯 | 第一行随模式变形（`: 命令` / `/ 过滤` / 确认），第二行左 flash 右 `● live` | 「这是活的」 |

另有两条工程机制值得抄：**动作表生成提示**（键位与提示同一张表，永不同步走样）与 **dirty + 16ms 帧节流 + 批量消费**（不闪烁靠机制，不靠祈祷）。

---

## 2. 为什么现在像 CLI（诊断）

三条，全部有代码证据：

**2.1 追加式输出，没有「当前画面」这个概念。**
`ui.rs` 的 7 个组合函数（`rule`/`section`/`kv`/`bar_list`/`show_question`/`show_verdict`/`summary_card`，`ui.rs:172-192`、`285`、`350`、`377`）都是 `&mut impl Write`，一次运行把整屏打印完就走。这本身**不是缺点**——正因为它们是纯 sink，全仓 69 处 `out: &mut impl Write` 参数让 TUI 有现成接缝（§7.1）。但没有「帧」就没有「当前选中」，也就没有选中行。

**2.2 宽度是全局探测的，不是面板的。**
`terminal_width()`（`ui.rs:104`）每次 `ioctl(STDOUT_FILENO)` 取宽，钳在 `[24,120]`，完全无视调用方传进来的 sink。多面板布局第一次尝试就会撞上它；唯一绕法 `SHUATI_WIDTH` 是进程级 env，一进程只有一个值。

**2.3 交互是问答式。**
`show_question` → 打印 `你的答案> ` → `read_line`（`drill.rs:63-69`），一次一问，判分后追加反馈。没有可导航的列表、没有就地重绘。`paint()`（`ui.rs:88`）只能改文字颜色，**够不到整行背景**——这就是选中行做不出来的根因。

> 这不是失手。11-30 的设计里这条是明写的取舍：*「终端交互纯行式 REPL：只用 stdin 行读 + stdout 打印，不用 raw mode / 方向键 TUI——tmux、zsh、Windows cmd 下行为一致」*。它换来了两周内落地 M2–M7 和 200+ 个测试。现在 v1.0.0 已发，该按「日常使用体验」重新定价。

---

## 3. 路线：B 混合（推荐）

四条路线（完整对比见 [选型简报 §4](../research/tui-options-brief.md)）：

| | A 全屏主程序 | **B 混合（推荐）** | C 就地增强 | D 桌面端 |
|---|---|---|---|---|
| 形态 | `shuati` 直接进 App | 子命令全留 + `shuati tui` / `--tui` | 仍行内，但重绘、真表格 | Tauri + Svelte |
| 新增依赖 | ratatui | ratatui（+insta） | 0–1 | tauri 2 + webkit |
| 改动面 | 重写全部分发与 20+ 命令分支 | **新增 `tui/` 模块，调用点不动** | 只改 `ui.rs` | 新前端 + IPC |
| 观感 | 高 | **高** | 中 | 最高 |
| 风险 | 管道/脚本/CI 全废 | **低，旧路径零回归** | 低 | 中高（打包、启动慢） |
| 人日 | 5–8 | **4–6（到可用）** | 2–3 | 10–15 |

选 B 的三条决定性理由：

1. **高频刷题的瓶颈是「启动到第一题」，不是像素。** 每天用十几次的工具，`shuati practice 常识判断 10` 一秒进题是资产；A 把每次刷题都变成「进 App → 导航 → 出题」，是净损失，还得再补一个 `--plain` 逃生门。
2. **改动面已经被现有 API 形状压到最小。** `ui::paint(Tone,&str) -> String`、`Tone` 六档语义色、69 处 `impl Write` 出口——这是天然接缝。B 是在上面**加一层渲染**，不是在 210 处调用点上动刀。
3. **中断与续刷语义是资产。** `input.rs` 的两次 Ctrl-C（`input.rs:74-81`）、`close_stale_sessions` 兜底、`resume` 断点续刷，构成「刷到一半可以安全退出」。A 用事件循环整体替换，等于把最难的会话收尾重做一遍。

不选 C 的原因很实在：没有 diff 渲染，中文宽字符原地重画极易残影，长期维护成本高于直接上 ratatui。不选 D：开机即用的刷题工具，多一个窗口就是多一档延迟，且 Linux 打包/签名/更新是全新工程量。

---

## 4. 目标形态

四屏（设计稿见 [docs/research/mockup/](../research/mockup/)，120×34 网格）：

### 4.1 首页（今日）
```
╭ 刷题 · 考编 ───────────────────────── 常识判断 · 第 12 天 ─╮
│ 今日    12 题 · 75% 正确      enter 开始   / 过滤   p 套卷  │
│ 待复习  12 到期 · 1 逾期      r 复习       s 统计   ? 帮助  │
│ 错题本  38 题                 : 命令       tab 切栏  q 退出  │
│ 题库    28,665 题 · 6 模块                                  │
│ 连续    12 天                                               │
╰─────────────────────────────────────────────────────────────╯
╭ 模块 [6] ──────────────────────╮ ╭ 本周 ────────────────────╮
│ 模块            题量   正确率   │ │ 一 二 三 四 五 六 日      │
│ ▌判断推理      8,198    55%     │ │ ▁ ▂ ▁ ▃ ▁ ▅ ▄            │
│  言语理解与表达 7,646    61%     │ │ 7 日 84 题 · 64%          │
│  常识判断      4,882    68%     │ ╰──────────────────────────╯
│  ...                            │ ╭ 继续 ────────────────────╮
╰─────────────────────────────────╯ │ 2025 山东 90 题 43/90     │
                                    │ enter 继续 · drop 放弃    │
                                    ╰──────────────────────────╯
 tab 切栏 · ↵ 开始 · / 过滤 · : 命令 · ? 帮助 · q 退出
 已连接 shuati/main · 12:03 同步                          ● 在线
```

这一屏把现有 `stats` 的全部信息（题库/今日/复习/错题/套卷/连续天数/7 日）与 `resume` 的入口压缩成一屏，**替代「进 REPL 敲 stats」**。

### 4.2 答题屏（practice / drill / review / paper 共用）
```
╭ 练习 · 常识判断 ─────────────────── 第 3/10 题 · 02:13 ─╮
│ [单选] 常识判断   来源 民法典 · 作答 2,341 次            │
│                                                          │
│ 下列不属于夫妻共同财产的是：                              │
│                                                          │
│ ▌ A  婚前房屋在婚后所得的租金                             │
│   B  夫妻关系存续期间，军人的复员费和自主择业费           │
│   C  赠与合同中确定只归一方的财产                         │
│   D  婚姻存续期间虽未实际取得，但明确可以取得的财产性收益 │
│                                                          │
│ ▰▰▰▰▰▰▱▱▱▱  3/10                                        │
├──────────────────────────────────────────────────────────┤
│ A-D 选择 · ↵ 提交 · s 跳过 · f 收藏 · n 笔记 · q 退出     │
│ 已记录 2 题 · 正确 2                              ● 在线  │
╰──────────────────────────────────────────────────────────╯
```
判分后**同一帧内**把选项变形成 ✓/✗ 两态并展开解析面板，底栏换成 `↵ 下一题 · e 展开解析`。这是观感收益最大的一屏：现在的「追加一段判分文本」变成「就地变色的选项」。

### 4.3 统计仪表盘
2×3 瓦片（今日 / 待复习 / 错题本 / 题库 / 连续 / 套卷）+ 下方模块分布条。对应现在 `stats` 的 12 个 `write_*` 区块（`stats.rs:497-514`），天然就是 6 个 Block。

### 4.4 表格屏 + 命令面板
`papers` / `notes` / `fav` / `wrong` / `modules` / `search` 全部进表格：三列（名称 `Flex` / 标签 `Cap` / 数字 `Exact(7)`），`enter` 全屏下钻。`:` 打开命令面板，把全部子命令变成可检索条目——**这是不重写 15k 行的关键**：子命令逻辑照旧，只是多一个入口和一个渲染目标。

---

## 5. 视觉规范

两层，不许跨层：

```
Palette（12 位）  base #1a1b22 · panel #15161c · border #2c2e3a · border_focus #bb9af7
                  text #c9ccd6 · muted #6b7080 · title #7dcfff
                  number #e0af68 · ok #9ece6a · bad #f7768e · accent #7aa2f7 · warn #e0af68
语义 token        title(body) / body / muted / number / ok / bad / border / border_focus
                  cursor_row(bg=#bb9af7, fg=#1a1b22, marker="▌ ") / header_row(#e0af68, 非 bold)
```

规则（抄 sofka，逐条对应 §1）：

- 加粗只给「标题」和「选中行」；表头不加粗。
- **数字单独一色**（#e0af68）——这是最便宜、最有效的层次手段。
- `bad` 只给「答错」和危险操作，不给普通提示（现在 `Tone::Warn` 一色两用，是要拆的）。
- 框内不画横线；分区靠圆角框与空行。
- 空态给 `muted` 一行 + **照样画完整个框**；加载态是 braille spinner + 已用毫秒，超过 300ms 才显示。
- 明暗：`NO_COLOR` 已有（`ui.rs:59`），补一条背景探测（OSC 11 / `COLORFGBG`），失败一律走暗色。

---

## 6. 技术方案

### 6.1 依赖与版本钉子
```toml
ratatui = { version = "0.30.2", features = ["crossterm_0_29"] }   # 0.30.2 才修宽字符 diff 残影（#2585/#2587）
ratatui-textarea = "0.9.5"    # 笔记编辑；不要用 tui-textarea 0.7（锁 ratatui 0.29，已停更）
unicode-width = "0.2.3"       # 替换手写 is_wide（ui.rs:466-490）
insta = "1.49"                # TestBackend 快照（dev-dependency）
```
`ratatui = "0.30.2"` 与 crossterm 0.29 必须**显式钉后端**，混配（如 television 的 0.30 + 0.28）是常见事故源。

### 6.2 代码落点：lib 内新模块，不是新 bin
`Db` 不 `Clone`、`client()` 是 `pub(crate)`、`from_client` 只在 `cfg(test)`（`db.rs:292-298`），同包第二个 bin 拿不到连接。所以 TUI 落在 `crates/shuati-cli/src/tui/`（模块），入口是 `main.rs` 里多一个分支 `"tui" => tui::run(...)`，外加 `practice/review/paper` 的 `--tui` 旗标。

### 6.3 事件循环
```
主循环（唯一持有 Terminal）:  EventStream + mpsc(DB 结果) → tokio::select! → 改状态 → draw
DB 任务:                    tokio::spawn → 结果走 mpsc
```
`Terminal` 不是 `Sync`，只能在主循环画。`main.rs:69` 的 `block_in_place + Handle::current().block_on` 必须留在非 TUI 分支，TUI 路径一律 `spawn` + `select!`，否则按键与 resize 全部停摆。

### 6.4 三件必须先做的事（否则每屏都要打补丁）

1. **宽度显式化**：`rule`/`section`/`bar_list` 补 `width` 参数，`terminal_width()` 降级为「默认值来源」。这是第一块多米诺（`rule_line`/`show_question` 已经收显式 width，照抄即可）。
2. **panic hook**：release 是 `panic = "abort"`（根 `Cargo.toml`），Drop guard 不执行。必须在 `ratatui::init()` **之前**装自己的 hook；`init()` 在非终端会 panic，前面要有 `IsTerminal` 守卫。
3. **中断模型二选一**：raw mode 关掉 `ISIG`，Ctrl-C 变成按键事件。`input.rs` 的 `libc::signal` + `_exit(130)` 与 crossterm 事件循环是两套模型，TUI 路径自己数按键（第一次优雅收尾、第二次硬退），非 TUI 路径一行不改。

### 6.5 降级守卫
```
进 TUI ⇔ stdout.is_terminal() && stdin.is_terminal() && NO_COLOR 未设 && TERM != dumb && !SHUATI_PLAIN
```
管道（`shuati stats > out.txt`）、`shuati practice < input.txt`、CI 永远走现有字符串路径。

### 6.6 测试
- 现在 `ui.rs` 有 16 个字符串断言测试，全部保留（行内路径不变）；
- 新增：`Tone → Style` 映射表单测 + `TestBackend(120,34)` + insta 整屏快照（题干换行、表格列宽、空态、判分后各一张）；
- 测试路径绝不调 `init()`（会开 raw mode）。

---

## 7. 分阶段计划

| 阶段 | 内容 | 验收 | 人日 |
|---|---|---|---|
| S0 | 宽度显式化、`Tone → Style` 映射、`unicode-width` 替换 `is_wide` | 现有 200+ 测试全绿，行内输出零变化 | 0.5–1 |
| S1 | 骨架（三带布局 + 双行底栏 + 主题）+ **首页只读屏** + 降级守卫 + panic hook | `shuati tui` 能进能出，`q` 干净退出；篡改宽度/管道仍走旧路径 | 1.5–2 |
| S2 | 表格屏（模块/套卷/笔记/错题）+ `:` 命令面板 | 列表可导航，`enter` 下钻，命令面板能跑全部子命令 | 1–2 |
| S3 | **答题屏**：把 `drill::run_questions` 一个循环改成 `Command/Event`，覆盖 practice / drill / 复盘重练三条路径 | 全屏答题，判分同帧变形，`f/n/s/q` 全可用 | 2–3 |
| S4 | review / random / paper 三套循环（**逐条保留 §8 语义分歧**） | 四档反馈用按键选；paper 保持 `active` 断点续刷 | 2–3 |
| S5 | 打磨：3 个皮肤、快照测试、README 与截图、`--tui` 文档 | 发布 v1.1.0 | 1–2 |

**合计 8–13 人日**；S1 结束即可截图给人看。

---

## 8. 风险

| # | 风险 | 缓解 |
|---|---|---|
| 1 | **终端所有权**（最高）：`terminal_width()` 假设终端只有 stdout，`input.rs` 假设进程只有一个读端 | S0 先把宽度改成显式传参；中断模型二选一 |
| 2 | **4 套答题循环的语义分歧**：收尾状态三分（abandoned / 保持 active / finished）、SM-2 写入时机三分、review 独有四档反馈（`drill.rs:72/93`、`paper.rs:1076-1088`、`random.rs:568`、`review.rs:638`） | 合并时逐条写进测试；任何「顺手统一」都视为行为变更 |
| 3 | `panic = "abort"` + raw mode：panic 后终端卡死 | panic hook 必须装且先于 `init()`；tmux 实测退出码 |
| 4 | 阻塞 I/O 在 async 里：`read_line` 的 `recv_timeout` 轮询会占住一个 worker；`block_in_place` 在 current_thread 下 panic | TUI 路径换 `spawn` + `select!`；不上单线程 runtime |
| 5 | CJK/emoji 宽度两套口径（手写 `is_wide` vs `unicode-width`） | S0 统一到 `unicode-width`，`display_width` 只留行内路径，测试逐条改 |
| 6 | 统计页数据成本：`stats` 6 次串行查询、拉 200 天 attempt、全量 review_item | 首页刷新先 `tokio::join!` + 只取所需字段；必要时加 5s 节流 |

---

## 9. 需要拍板的三件事

1. **形态**：B 混合（推荐）／ A 全屏主程序 ／ C 就地增强 ／ D 桌面端。
2. **答题页是否进全屏**：推荐「进」（观感收益最大），但保留 `shuati practice` 行内模式作为降级与脚本路径。
3. **第一屏**：推荐「只读首页」（不动会话状态机，失败可无缝回退），而不是先啃答题屏。

拍板后我按 S0 → S1 开工，S1 交付物就是可截图的一屏。

---

## 10. 决策记录（2026-12-02 拍板）

| 事项 | 决定 | 备注 |
|---|---|---|
| 形态 | **A 全屏主程序** | 用户拍板；`shuati` 无参数直接进 App |
| 第一段 | **S0 + S1** | 先基建、再只读首页屏 |

**实现口径（A 与 B 的唯一差异是默认路由）**：仍按 B 的结构建 `tui/` 层与可复用的数据接口，但把「无参数 `shuati`」路由到 App；`shuati <子命令>` 全部保留原行为，另留 `--plain`（及 `SHUATI_PLAIN=1`）强制走行内输出。这样拿到 A 的观感，同时不丢管道、脚本与降级能力——否则 A 以后还得回来补一遍。

S0 实际范围（比 §7 收敛了一处）：宽度显式化（`rule_at` / `show_question_at` / `summary_card_at`）+ `unicode-width` 替换手写 `is_wide`；`Tone → Style` 映射挪到 S1，与首批 ratatui 消费者一起落地，避免引入未使用的死代码。

### 10.1 落地时发现的两个事实（对报告的更正）

1. **argv 目前根本不分发**：`shuati stats < /dev/null` 实测只打印横幅与帮助，然后走 REPL 读 stdin。也就是说「保留子命令作为脚本入口」这条论据在现状下不成立——现在唯一的脚本路径是 `echo "stats" | shuati`。因此 A 的路由实现是：`shuati`（无参数）与 `shuati tui` 进全屏，其余参数维持现状（打印帮助进 REPL），`--plain` / `SHUATI_PLAIN=1` 强制行内。要真正支持一次性命令，得另做一轮 argv 分发（不在 S1 范围）。
2. **REPL 的每条命令都还在**，所以「A 观感 + 命令能力」不冲突：全屏退出后仍是一模一样的 REPL。

---

## 11. 实施记录（2026-12-02，S0 + S1 已完成）

**S0（基建）**
- `ui.rs`：新增 `rule_at` / `show_question_at` / `summary_card_at`，宽度由调用方显式传入；老函数保留为「按终端宽度」的薄包装，210 处调用点零改动。
- `display_width` 换成 `unicode-width`（grapheme 级），删除手写 `is_wide` 区间表；新增组合 emoji / ZWJ 序列宽度测试。
- 新增 `tui/theme.rs` 的 `tone_style(Tone) -> Style` 映射（S0 欠的那层，随 S1 落地）。

**S1（首页只读屏）**
- 新模块 `crates/shuati-cli/src/tui/`：`mod.rs`（守卫 / `try_init` + Drop 恢复 / 事件循环）、`theme.rs`（palette + 语义样式）、`home.rs`（三段布局 + 模块表 + 本周趋势 + 继续面板 + `?` 帮助弹层）。
- `stats.rs` 新增 `HomeData` 与 `home_data(&Db)`：5 路查询并发（`tokio::join!`），复用 `flow` 同一套取数口径，只返回数据结构不写字节。
- `main.rs`：启动序列抽成 `load_config()`；路由 `shuati`（无参数）/ `shuati tui` → 全屏，其余参数与 `--plain` / `SHUATI_PLAIN` → 行内。
- 降级守卫：stdin/stdout 都是终端 + `NO_COLOR` 未设 + `TERM != dumb` + `SHUATI_PLAIN` 未设。

**验证**
- `cargo test -p shuati-cli` → 226 passed / 0 failed / 1 ignored（含 tui 19 个新测试、stats 3 个 HomeData 测试），另有 bin 5 + 集成 5。
- `cargo clippy -p shuati-cli --all-targets` → 零告警（仅 bin 链接的 `__eh_frame section too large` 提示，属 debug 体积）。
- 真机（tmux 120×34，线上库）：进得去出得来；`j/k` 移动高亮、`r` 刷新（同步时间跳变、失败只写状态行）、`?` 帮助弹层、`q`/`Ctrl-C` 退出码 0；选中行整行 `#bb9af7` 底 + `▌`（ANSI 取证）。
- 降级：`SHUATI_PLAIN=1`、`shuati --plain`、以及 `shuati <其他参数>` 全部保持行内 REPL，零回归。
- 真机帧文本存档：[docs/research/mockup/s1-real-home.txt](../research/mockup/s1-real-home.txt)。

**已知差异（不是 bug）**
- 「本周」是滚动 7 日（今天周三 → `周四 … 周三`），不是固定周一到周日。
- 头部右侧与「继续」面板**只提示真能按的键**（`r/?/j·k/q`）；`enter 开始`、`: 命令`、`/ 过滤` 这些 S2+ 的动作没有提前摆出来——提示与手柄不同步比少提示更糟。

---

## 12. 实施记录（2026-12-02 晚，S2 完成）

**S2a 命令面板 + 输出面板**
- `tui/commands.rs`：命令目录（18 条）+ 白名单执行器。只读命令直接调既有 `flow`，把输出收进 `Vec<u8>`；写操作（`migrate` 非 status、`retag apply`、非 `sync status`）与交互命令（practice/review/random/paper/resume/login）**拒绝执行**并说明原因——面板里没有确认框，宁可不做。
- `tui/palette.rs`：底部锚定、输入即过滤、↑↓/`Ctrl-j·k` 选、回车执行（空输入执行选中项）。
- `tui/output.rs`：整屏可滚动文本，`j/k`、空格/PageDown 翻页、`g/G` 首尾、`esc` 返回；`▎` 开头的区块标题按标题色渲染。
- 外壳改成 `App { home, overlay }`，Overlay = Palette / Output / Table；`Ctrl-C` 任何层都退出，`esc` 逐层返回。

**S2b 表格屏**
- `tui/tables.rs`：套卷 / 笔记 / 错题三类列表。表头不加粗、数字列右对齐、选中行整行聚焦底 + `▌`、空表照画框线 + 空态文案；列宽用 `Constraint`，截断宽度按同一组约束二次求解（80/100 列下标题都卡在列边界）。
- 数据接口（新增，未改既有函数）：`paper::paper_rows`（复用 `fetch_papers`，序号与 `paper <序号>` 同源）、`note::table_rows`（模块/题干一次 `IN $ids` 批量补齐，取代逐行往返）。
- 翻页键：`空格`/`PageDown`/`PageUp` 走 15 行，`g`/`G` 首尾；状态行 `共 N 条 · k/N`，笔记与错题命中 200 条上限时追加「仅前 200 条」。

**验证**
- `cargo test -p shuati-cli` → **252 passed / 0 failed / 1 ignored**（tui 相关新增 30 个），bin 5 + 集成 5 全过。
- `cargo clippy -p shuati-cli --all-targets` → 零告警。
- 真机（tmux 120×34，线上库）：`:` 面板过滤/执行 stats（40 行输出，`G` 到 `第 40/40 行`）；`practice` 被拒绝并给出原因；`p` 套卷 515 行、`G` 到 `515/515`；`n` 空态文案；`w` 错题 1 条（`逾期 1 天`）；`esc` 逐层返回、`q` 退出码 0。

**遗留（S3 前）**
- 表格屏只有 `j/k`/翻页/首尾，**没有 enter 动作**（开卷、进题、跳转）——那是 S3 与答题屏一起接。
- 笔记/错题固定取前 200 条，无分页；套卷 515 行整表进内存（真机滚动顺畅，首帧无明显延迟）。
- 命令输出是纯文本（捕获期间关掉 ANSI 着色），不会着色；要着色得给 `commands` 加一层 SGR → `Text` 的解析。

---

## 13. 实施记录（2026-12-02 深夜，S3a 完成）

**答题屏（TUI 内作答）**
- `tui/drill.rs`：会话循环。复用 `domain::{Session, grade}` 与既有 DB 写入（`create_session` / `record_attempt` / `finish_session` / `review::on_practice_answer`），语义对齐行内 `drill::run_questions`：每题写 attempt、对错喂 SM-2、`q`/`Esc` 收尾标 `abandoned` 并回填计数、答完标 `finished` 出小结。
- `tui/answer.rs`：绘制层。标题/进度/题目面板（徽标+题干折行+选项）/判分行/解析面板/双行底栏；Asking 选中行整行底色 + `▌`，Judged 同帧变 ✓/✗ 并右对齐「正确答案 / 你选的」；小结卡显示题量/答/对/正确率/用时。
- 入口：首页 `Enter`（按当前选中的模块开练 10 题）；`:` 面板输入 `practice …`（同一套 `practice [模块] [N] [--wrong|--new]` 语法，落在 `drill::parse_practice_args`）。
- 键位：`A-D` 勾选（多选继续累加）、`↵` 提交/下一题、`s` 跳过（不写 attempt）、`f` 收藏（与行内同一实现）、`q`/`Esc` 退出并收尾。

**修掉的两个真机问题**
1. 提交后不重绘：`Next::Submit` 分支只 await 数据库、没置脏，界面停在作答态。已改为动作后统一 `mark()`。
2. 小结「题量」与「答」同源：`SummaryView` 缺 `total`，跳题时会把题量算少。已补 `total` 字段。

**验证**
- `cargo test -p shuati-cli` → **263 passed / 0 failed / 1 ignored**；`cargo clippy -p shuati-cli --all-targets` → 零告警。
- 真机（tmux 120×34，线上库）整场跑通：`Enter` 开练 → 选 `A` → `↵` 提交（同帧 ✓/✗ + 判分行 + 解析）→ `↵` 下一题（2/10）→ `s` 跳过 → `f` 收藏（状态行「已收藏」、提示变 `f 已收藏`）→ `q` 回首页，今日/错题本/连续天数即时刷新。
- 副作用：这次真机冒烟在线上库留下了约 4 条 attempt、2 条 review_item 与 1 条收藏（今日统计随之变化）。要清掉得手工删，或接受当作真实刷题记录。

**S3b 待办（下一轮）**
- `review` 四档反馈（again/hard/good/easy）的按键选择与写入口径（review 是「先反馈后落库」，与 drill 相反，不能顺手统一）。
- `random` 双层循环（外层换题、内层重问）与「含图题默认跳过」。
- `paper`：TUI 内开卷，`q` 时**保持 active** 并保存 cursor（不能沿用 abandoned 语义），`resume` 从 cursor 继续。
- 解析展开键 `e`（answer.rs 已预留不画提示，drill 加绑定后再显示）。

---

## 14. 实施记录（S3 续：复习四档已进 TUI）

**语义差别先钉死**：复习是「先出反馈、再落库」，与练习「提交即落库」相反。代码里用显式的 `Mode::{Practice, Review}` 区分，不靠布尔开关：

| 行为 | Practice | Review |
|---|---|---|
| 提交后 | 立即写 attempt + SM-2（good/again） | 只判分，**不落库** |
| 反馈 | 无 | `a/h/g/e` 四档；回车取建议档（对→good，错→again），与行内 `ask_grade` 一致 |
| 落库 | 提交时 | 档位定稿后（attempt 带 `review_grade` + SM-2 + 推进 cursor） |
| 收尾 | `finish_session` | `close_session`（带用时） |

**新增**
- `review.rs` 公开薄封装（只增不改）：`NextReview`、`queue`、`start_session`、`submit`、`close` —— 行内 `flow_on` 一行未动。
- `drill.rs`：`Mode`、`start_review`、`apply_grade`、`grade_action`（纯函数，可单测）。
- `answer.rs`：`AnswerView.grade_prompt`，判分后底栏变 `a 重来 · h 困难 · g 良好 · e 简单 · ↵ 建议`。
- 入口：`:` 面板输入 `review [N]`（默认 20）。

**验证**
- `cargo test -p shuati-cli` → 264 passed / 0 failed / 1 ignored；`clippy --all-targets` → 零告警。
- 真机（线上库，到期 1 题）：`:` → `review` → 答题 → `↵` 提交（出现四档提示、状态行「反馈定稿前不落库」）→ `g` 良好（状态行「已记录 · good · 下次 1.0 天后」）→ `↵` 出小结（题量 1 · 答 1 · 对 0 · 用时 00:16）→ 返回首页。

**S3 剩余**
- `random`：双层循环（外层换题、内层重问）、含图题默认跳过。
- `paper`：TUI 内开卷；`q` 必须**保持 active** 并保存 cursor/elapsed（不能沿用 abandoned），`resume` 从 cursor 继续。

---

## 15. 实施记录（S3 续：套卷进 TUI）

**语义**（由 `paper.rs` 的公开薄封装保证，行内 `start_flow`/`run_session` 一行未动）：
- 每题写 attempt，**只有答错**才 `review::on_practice_answer`；
- `q`/`Esc` → 保存 cursor + 计数 + 累计耗时，会话保持 `active`（不是 abandoned）；
- 答完最后一题走 `finish_and_report` 同一套交卷写入（计数由 attempts 汇总）。

**新增**
- [paper.rs](crates/shuati-cli/src/paper.rs)：`PaperHandle` + `prepare` / `resume_latest` / `record_answer` / `save_progress` / `finish`。
- [tui/paper.rs](crates/shuati-cli/src/tui/paper.rs)：套卷答题屏（复用 `answer.rs` 的作答/判分/解析/小结），按键 `A-D`、`↵` 提交/下一题、`s` 跳过、`f` 收藏、`q` 保存退出。
- 入口：`:` → `paper <序号|关键词>` 开卷、`resume` 续最近一条 active。

**验证**
- `cargo test -p shuati-cli` → 266 passed / 0 failed / 1 ignored；`clippy --all-targets` 零告警。
- 真机：`paper 1` 开 129 题的卷 → 答第 1 题（判分 + 解析 + 状态行「已记录 · 答对不计入复习调度」）→ `q` 保存回首页 → `resume` 续到「第 2/129 题 · 用时 00:10」（cursor 与累计耗时都保住了）→ `q` 退出。

**S3 剩余**：`random`（无限模式：外层换题、内层重问、含图题默认跳过、q → finished）。下一轮做。

---

## 16. 实施记录（S3 收口：无限模式 + 全模式真机验证）

**无限模式（random）**
- `random.rs` 公开薄封装：`RandomHandle` + `prepare` / `record` / `close`（候选池、attempt、SM-2、进度保存都复用既有私有实现，行内 `flow` 一行未动）。
- `tui/random.rs`：不设总量，答完即换题（随机取、避免连续重复）；`s` 跳过不写 attempt；`q` 收尾把会话置 `finished` 并出小结。
- `answer.rs` 补无限模式的表达：`total = 0` 时标题写「第 N 题」（不再出现 `1/0`），进度行换成 `∞ 无限模式`。

**S3 全模式状态**

| 模式 | 入口 | 落库语义 | 收尾 | 真机 |
|---|---|---|---|---|
| practice / drill / 复盘重练 | `↵`（首页）或 `: practice …` | 每题 attempt + SM-2 | `abandoned` / `finished` | ✅ |
| review | `: review [N]` | **先反馈后落库**（a/h/g/e） | `close_session` | ✅ 1/1 整场 |
| paper | `: paper <序号>` / `: resume` | 每题 attempt，错才进复习调度 | `q` 保存并保持 **active** | ✅ 开卷→保存→续到 2/129 |
| random | `: random [-i] [--wrong\|--new]` | 每题 attempt + SM-2 | `finished` | ✅ 答题→换题→小结 |

**验证**
- `cargo test -p shuati-cli` → **267 passed / 0 failed / 1 ignored**（bin 5 + 集成 5 全过）；`clippy --all-targets` 零告警。
- 真机（tmux 120×34，线上库）四种模式都进出过：random 答题 → `↵` 换到第 2 题 → `q` 出小结（题量 1 · 答 1 · 对 1 · 100%）。

**S3 遗留（不是缺口，记录在案）**
- 解析展开键 `e` 仍未绑定：解析面板常显并裁剪，等需要长解析滚动时再加。
- 命令输出面板是纯文本（捕获时关掉 ANSI），未做 SGR → 样式解析。
- 表格屏仍无 `enter` 动作（开卷/进题要等 S3 后的导航层统一设计）。

---

## 17. 收口（2026-12-02）

**线上库清理**：本轮真机冒烟写入的 6 条 `practice_session`、5 条 `attempt`、3 条新建 `review_item`、1 条收藏已按 id 精确删除；被冒烟改过的一条既有 `review_item` 已回滚为「learning / 到期 / ease 2.5 / repetitions 0 / wrong_count 1」。清理前的原始行备份在 `/tmp/shuati-cleanup-backup.json`。

**解析展开**：答题屏加 `e` 切换解析面板（`AnswerView.show_explanation`），drill 判分态生效。

**提交**：`6963c33 feat(tui): 全屏界面 S0–S3——首页、命令面板、表格屏、四种答题模式`。

**仍未做（明确记录，不假装完成）**
- 命令输出面板是纯文本：捕获时关掉 ANSI，没有做 SGR → `ratatui::Text` 的样式解析。
- 表格屏没有 `enter` 动作：套卷开卷要在表格里回车进 paper 屏，笔记/错题要进详情。
- 发布材料（README 的 TUI 章节、新截图、版本号）未动——等用户明确要求。

**补充**：表格屏已接 `enter`——套卷行回车直接开卷（复用 paper 屏）；笔记/错题行回车进详情面板（列名: 值）。命令输出面板的 SGR 样式解析仍未做。

**补充 2**：命令输出面板已支持 SGR——`commands::run_line` 不再关掉 ANSI，`tui/output.rs` 新增 `parse_ansi_line`，把 `0/1/2/22/31–36/39` 解析成 ratatui 样式；认不出的序列直接丢弃，不会漏出乱码。至此 §17 列的遗留项清零。
