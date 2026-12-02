# shuati-cli 终端界面技术选型与路线对比简报

调研日期：2026-12-02（版本号均为 crates.io / docs.rs 实查值，非回忆值）。
对象：`crates/shuati-cli`（15,611 行，零第三方 UI 依赖，`ui.rs` 裸 ANSI + 手写 CJK 宽度，`practice/review/paper` 全是 print + 读 stdin）。

**一句话结论：走 B（混合）——保留全部子命令，新增 `shuati tui` 全屏入口，答题页可选进全屏；主选 ratatui 0.30.2 + crossterm 0.29（经 ratatui 的 `crossterm_0_29` feature 锁定）。**

---

## 1. 现役生态核对

| 组件 | 最新稳定版 | 发布 | 本项目取用 | 关键 API / feature |
|---|---|---|---|---|
| ratatui | **0.30.2** | 2026-06-19 | 主依赖 | MSRV 1.88；仍未 1.0；default = `all-widgets` `crossterm` `layout-cache` `macros` `underline-color` |
| ratatui-core / -widgets / -crossterm | 0.1.2 / 0.3.2 / 0.1.2 | 2026-06-19 | 间接 | 0.30 起拆分为独立 crate，应用只依赖 `ratatui` 即可 |
| crossterm | **0.29.0** | 2025-04-05 | 经 ratatui 透传 | `events`（默认）、`event-stream`（引 futures-core）、`bracketed-paste`、`osc52`、`use-dev-tty`、`windows` |
| tui-textarea | 0.7.0 | 2024-10-22 | **不用** | 锁 `ratatui ^0.29`，与 0.30 不兼容，两年未更新 |
| ratatui-textarea | **0.9.5** | 2026-11-28 | 需要时用它 | ratatui 官方 fork，依赖 `ratatui-core ^0.1` / `ratatui-widgets ^0.3`，带 `search` `serde` |
| rat-text | 3.2.0 | 2026-11-29 | 备选 | 基于 ropey 的编辑器内核，拖入 rat-salsa 家族 10+ 小 crate |
| unicode-width | **0.2.3** | 2026-10-28 | 间接 | ratatui-core 直接依赖 `>=0.2.0`；但宽度判定走 grapheme 聚类 |
| anstyle / anstyle-parse | **1.0.14** / **1.0.0** | 2026-03-13 / 2026-02-11 | 建议 | anstyle 是 ratatui-core 的可选依赖（`^1`）；anstyle-parse 只做解析，用来自测旧 SGR 输出 |
| ratatui-image | **11.1.0**（12.0.0-rc.3 为 pre） | 2026-09-17 | 暂不 | 默认 feature 含 `chafa-dyn`（需 libchafa + pkg-config），只留 halfblocks 要 `default-features = false` |
| arboard | **3.7.0** | 2026-10-15 | 桌面端才用 | 依赖 x11rb / windows-sys / objc2；SSH 下无效 |
| insta（快照） | 1.49.0 | 2026-10-03 | 建议 | `assert_snapshot!` 配合 TestBackend |

**API 现状（0.30.2 实查 docs.rs）**

- 入口：`ratatui::run(|terminal| ...)`（0.30 新增，自管初始化与恢复）、`init()/try_init()`、`restore()/try_restore()`、`init_with_options()`（自定义 Viewport，行内渲染就靠它），返回类型 `DefaultTerminal`。
- `init()` 会做三件事：开 raw mode、进 alternate screen、**安装恢复终端的 panic hook**；任一步失败直接 panic。
- `ratatui::crossterm` 是 re-export（`pub use ratatui_crossterm::crossterm`），不必单独声明 crossterm 版本，但要用 feature `crossterm_0_28` / `crossterm_0_29` 显式钉后端版本——television 就混用了 ratatui 0.30 + crossterm 0.28，这类混配是常见事故源。
- Widget 契约没变：`fn render(self, area: Rect, buf: &mut Buffer)`；`StatefulWidget { type State; fn render(self, area, buf, state: &mut Self::State) }`。`Constraint` 仍是六档 `Min/Max/Length/Percentage/Ratio/Fill`。
- 0.30 的破坏性变更要留意：`Alignment` 拆成 `HorizontalAlignment` / `VerticalAlignment`；`Backend` 改用关联类型 `Error`（`TestBackend::Error = Infallible`）；`Bar::label/value` 改收 `Into<>`；`List` 高亮符号样式化。
- 测试：`ratatui::backend::TestBackend::new(w, h)` + `Terminal::new(backend)`，断言 `assert_buffer_lines` / `assert_buffer`，或喂给 insta 做快照。

---

## 2. 工程陷阱（本项目会真实撞上的）

**2.1 raw mode + alternate screen 与 tokio 多线程 runtime**

crossterm 文档写死两条：`read/poll` 与 `EventStream` **不能混用**，也不能跨线程调用。所以事件只能有单一来源。推荐形态：`EventStream`（feature `event-stream`）在主循环里与 DB 结果 channel 一起 `tokio::select!`；DB 走 `tokio::spawn` 发 `mpsc` 回传，主循环只做「收事件 → 改状态 → `terminal.draw`」。`Terminal` 不是 `Sync`，只能在主循环里画，不能在 DB task 里画。

本仓库现在在同步流程里用 `tokio::task::block_in_place` + `Handle::current().block_on`（`src/main.rs:69`）——这套写法在 TUI 里是致命伤：主循环一旦 `block_on` 等 DB，按键与 resize 全部停摆，`block_in_place` 还要求 multithread runtime（`Cargo.toml` 里确实是 `rt-multi-thread`）。TUI 路径必须换成 `spawn` + `select!`，把那两处 `block_in_place` 留在非 TUI 分支。

**2.2 CJK 与 emoji**

`ui.rs:441` 的 `display_width` 是 char 级 `is_wide` 区间判定（0x1100..=0x115F 等），ratatui 走 `unicode-width` + `unicode-segmentation` + `unicode-truncate`，按 grapheme 聚类算宽度。两套语义不等价：`👍🏽`（基字符 + 肤色修饰符）按 char 求和得 4 列，实际只占 2 列；ZWJ 序列（👨‍👩‍👧）高估更狠。进 TUI 后表格一律用 `Table` + `Constraint`，不要再 `pad_display` 手补空格——那个函数是给行内输出用的。

换行同理：中文题干要交给 `Text::wrap` / `Line::wrap`，自己按字符数折行会在标点处破位。另外宽字符还有 diff 残影问题：0.30.2 修了「宽 cell 被窄 cell 覆盖时尾格不刷新」（PR #2587，修 #2585），而 yazi 至今仍在 `Cargo.toml` 里 `[patch.crates-io] ratatui-core = { git = ..., branch = "fix_buffer_diff_wide_cells" }` 打补丁——版本必须钉 0.30.2，别用 0.30.0/0.30.1。

**2.3 tmux / SSH / NO_COLOR / 管道降级**

`ui.rs:59` 的 `color_enabled()` 已经处理 `NO_COLOR`、`TERM=dumb`、非终端三档，这套判断可以直接抽成 `should_use_tui()`：`std::io::stdout().is_terminal() && stdin.is_terminal() && NO_COLOR 未设 && TERM != dumb && !SHUATI_PLAIN`。双端都要判——`shuati practice < 题库` 时 stdin 是文件，进 raw mode 会读到 EOF 直接空转。

管道输出（`shuati stats > out.txt`）永远走现有 `cmd_*` 字符串路径，不进 alternate screen。SSH 下要留意：OSC 52 复制需要终端/ tmux 放行（tmux 要 `set-clipboard on`），图题协议（sixel / kitty）在 tmux、SSH 下基本不可信；`ratatui-image` 的 picker 会先猜 env 再查终端，最后回落 halfblocks——本仓库已有「含图」标签且 `random` 默认跳过图题，图题建议留到阶段二。

`crossterm` 的 `use-dev-tty` feature 可以在 stdin 被占用时改从 `/dev/tty` 读事件，是给「`shuati practice | tee` 这种混合场景」留的后门，不必一开始就开。

**2.4 panic 后终端恢复**

workspace 的 release profile 是 `panic = "abort"`（`Cargo.toml:16`）——**Drop guard 不会执行**，靠 `impl Drop for App` 恢复终端必然留下乱码终端。必须走 panic hook：`init()` 自带一个（它恢复终端），但文档要求在**装完自己的 hook 之后再调 `init()`**，否则自己的 hook（比如写崩溃日志）在终端还没恢复时就打印了。另外 `init()` 失败会 panic，所以 `should_use_tui()` 的守卫要放在它前面。

**2.5 按键语义的变化**

raw mode 关闭 `ISIG`，Ctrl-C 不再产生 SIGINT，而是 `KeyCode::Char('c')` + CONTROL 的键事件。现在 `input.rs` 那套「sigaction 置位 + 100 ms 轮询 + 两次 Ctrl-C 硬退」在 TUI 里收不到信号，按键计数得自己在事件循环里做。好消息是它服务的「第一次优雅收尾、第二次 `_exit(130)`、异常退出靠 `close_stale_sessions` 兜底」语义可以原样搬到事件循环，非 TUI 分支一行不用改。

**2.6 Windows**

crossterm 默认 feature 含 `windows`，会自动开 VT 处理。真正的坑是 `KeyEventKind`：Windows 上按键会同时报 Press / Release / Repeat（Unix 只有 Press），不过滤就会出现「按一次回车提交两次」。crossterm 0.29 新增了 `Event::is_key_press()`（还有 `is_key_repeat/is_key_release`），所有按键 matches 都从它起手。alternate screen 在 Windows Terminal 正常，老 conhost 建议直接降级。

**2.7 TestBackend 快照测试**

可行且成本低。`ui.rs` 现在有 16 个单测跑的是字符串断言，改造时保留两条轨：`Tone → ratatui::style::Style` 的映射表单测（可以顺手用 anstyle-parse 把旧 `paint()` 输出解析回来做等价校验），加上 `TestBackend` + insta 的整屏快照（题干换行、表格列宽、空状态各一张）。注意测试路径绝不能碰 `init()`（它会开 raw mode）。

---

## 3. 参考产品：抄哪一点

**k9s**（Go，derailed/tview + tcell）：一屏三带——顶栏上下文、中间资源表、底部快捷键条；`:命令面板` 收所有低频操作；表格选中行整行反色 + 光标列。抄「三带布局」和「命令面板」：shuati 的模块/题量/到期数天然是顶栏三段数字。

**lazygit**（Go，tcell v3 分支）：左右多面板 + 面板栈，键位随焦点变化，底部常驻 contextual keybinding 行；弹窗只用确认框。抄「键位提示跟着焦点走」——答题页的 `f/n/s/q` 提示条应该只在答题页出现。

**yazi**（Rust，直接用 ratatui-core 0.1.2 + ratatui-widgets 0.3.2，`:main` 分支还 patch 了 ratatui-core 的宽字符 diff）：三栏文件管理 + 异步预览 + 状态栏，预览未完成时给骨架而不是空白。抄「异步加载占位」——题干在 DB 返回前不能闪一屏空白。

**btop**（C++23，无 crate 可抄）：顶部关键数字卡片、分区标题带快捷键字母、颜色分级（正常绿/接近阈值黄/超限红）。抄「颜色只表达状态」，这跟 `ui.rs` 现有的 `Tone` 语义完全一致。

**gitui**（Rust，**ratatui 0.30 + crossterm 0.29 + ratatui-textarea 0.8**，`default-features = false`）：tab 分页 + 列表/详情双栏 + 弹窗确认；它是最接近本项目的活体样本，依赖组合可以直接照抄。

**television / fzf**：全屏模糊搜索 + 预览窗格，输入即筛，回车即选。抄「增量搜索」——`search` / `drill` 是全屏化收益最高的两个命令。

**bottom**（Rust，ratatui 0.30.2 + ratatui-crossterm 0.1.2，显式 `crossterm_0_29`）：多 tab 仪表盘 + 可缩放图 + 布局配置持久化。抄「显式钉后端版本」的写法和 widget 组合方式。

**spotify-tui**（Rust，`tui 0.16` + crossterm 0.20，已停更）：反面教材，证明 tui-rs 时代的 API 与状态管理模型已经不能用；不必读源码。

---

## 4. 四条路线对比

| 维度 | A 全屏主程序 | B 混合（`shuati tui` + 答题全屏） | C 就地增强 | D Tauri + Svelte |
|---|---|---|---|---|
| 新增依赖 | ratatui（+crossterm 透传）、insta | 同 A | anstyle（可选） | tauri 2、Svelte 5、webkit2gtk |
| 编译/包体 | +约 10 个 crate | 同 A | 0-1 | 最重，Linux 打包要 webkit2gtk |
| 改动面 | 重写 `main` 分发，22 个命令分支全部改签名 | 新增 `tui/` 模块；`ui.rs` 的 `paint` 变 Style 映射；210 处调用点**不动** | 只改 `ui.rs` + 少数字符串拼接 | 新前端 + IPC 命令层 |
| 观感收益 | 高 | 高 | 中（仍是追加式输出） | 最高 |
| 风险 | 高：管道/脚本/CI 场景全废 | 低：旧路径零回归 | 低 | 中高：跨平台打包、启动慢 |
| 人日粗估 | 5-8 | 4-6 | 2-3 | 10-15 |
| 对「每天高频刷题」匹配度 | 中 | **最高** | 中 | 低 |

**A 全屏主程序**：`shuati` 直接进 App，观感最接近 k9s。但代价是 `shuati stats | grep`、`shuati practice < input.txt`、CI 里跑一次统计这些用法全部失效，必须再造一套 `--plain` 逃生门——本质是把 B 做了一遍还多背一份兼容包袱。

**B 混合**：22 个命令分支（`src/main.rs:162-265`）原样保留，新增 `shuati tui` 进全屏；`practice/review/paper` 增加 `--tui`（或 `SHUATI_UI=tui`）。关键论据：现有输出层是**纯字符串 API**——`ui::paint(Tone, &str) -> String`、`bar/rule/badge/kv` 都返回 String 或写 `out: &mut impl Write`，全仓 69 处 `out: &mut impl Write` 参数。所以改造是「新增一层渲染」而不是「重写 210 处调用」：`Tone` 六档直接映射 `Style`，`display_width` 留给行内路径，TUI 路径用 ratatui 自己的宽度。

**C 就地增强**：不引 ratatui，自己发 `\x1b[?25l`、用 `\x1b[2K` 重绘，把 `stats` 做成真表格、答题页做成原地刷新的一块面板。收益真实但天花板明显：没有 diff 渲染，一改就要整段重画，中文宽字符下重画极易残影；长期维护成本高于直接上 ratatui。

**D 桌面端**：`src-tauri` 已是 workspace 成员（包名 `app-scaffold`，tauri 2 + Svelte 5 + adapter-static），`cargo build -p shuati-cli` 不构建它，但 `--workspace` 会。观感天花板最高，可「刷题」这个动作的核心优势是零启动成本，开一个窗口反而比终端慢一个数量级；且 Linux 打包、签名、自动更新全是新工程。不建议现在做。

---

## 5. 推荐排序与理由

**B > C > A > D。** B 是唯一在「观感提升」与「不破坏现有 15.6k 行」之间不用二选一的路。

三条决定性理由：

1. **高频场景的瓶颈是「启动到第一题」，不是像素。** B 保留 `shuati practice 模块 10` 一秒进题，同时提供 `shuati tui` 给需要全局视野的统计/浏览时刻；A 把每次刷题都变成「进 App → 导航 → 出题」，对每天用十几次的工具是净损失。
2. **改动面被现有 API 形状压到了最小。** `paint` 返回 String、`Tone` 是语义色、69 处 `&mut impl Write` 出口——这是给 TUI 留好的接缝。B 的新代码集中在一个新模块，旧路径回归风险接近零；C 看似更轻，但要自己造 diff 渲染，长期成本反而更高。
3. **中断与续刷语义是资产，不能丢。** `input.rs` 的两次 Ctrl-C、`close_stale_sessions` 兜底、`resume` 断点续刷，构成了「刷到一半可以安全退出」的体验；A 用事件循环整体替换它，等于把最难的分布式状态收尾重做一遍。

落地顺序建议：先做只读屏（`stats` 仪表盘，数据全是聚合查询，无写入）+ `search`/`drill` 的全屏列表；跑通 TestBackend 快照与降级守卫后，再把 `practice` 答题页搬进全屏。版本钉子：`ratatui = { version = "0.30.2", features = ["crossterm_0_29"] }`，笔记编辑用 `ratatui-textarea 0.9.5`，**不要**引 `tui-textarea`。

## 来源

- https://crates.io/crates/ratatui · https://docs.rs/ratatui/0.30.2/ratatui/
- https://docs.rs/ratatui/0.30.2/ratatui/fn.init.html · /fn.restore.html · /backend/struct.TestBackend.html
- https://docs.rs/ratatui-core/0.1.2/ratatui_core/layout/enum.Constraint.html · /widgets/trait.Widget.html · /trait.StatefulWidget.html
- https://github.com/ratatui/ratatui/blob/main/CHANGELOG.md（0.30.0 破坏性变更、0.30.2 宽字符 #2585/#2587）
- https://crates.io/crates/crossterm · https://docs.rs/crossterm/0.29.0/crossterm/event/index.html · /struct.EventStream.html · /crossterm/clipboard/
- https://crates.io/crates/ratatui-textarea · https://crates.io/crates/tui-textarea · https://crates.io/crates/rat-text
- https://crates.io/crates/unicode-width · /anstyle · /anstyle-parse · /ratatui-image · /arboard · /insta
- https://github.com/extrawurst/gitui/blob/master/Cargo.toml · https://github.com/sxyazi/yazi/blob/main/Cargo.toml · https://github.com/ClementTsang/bottom/blob/main/Cargo.toml · https://github.com/alexpasmantier/television/blob/main/Cargo.toml · https://github.com/derailed/k9s/blob/master/go.mod · https://github.com/jesseduffield/lazygit/blob/master/go.mod
- 本仓库：`crates/shuati-cli/src/ui.rs`（`color_enabled` L59、`display_width` L441）、`src/input.rs`（轮询模型）、`src/main.rs:69`（`block_in_place`）、`Cargo.toml`（`panic = "abort"`）
