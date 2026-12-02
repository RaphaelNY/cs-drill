# shuati-cli 现有实现接缝审计

审计对象：`crates/shuati-cli`（`src/` 21 个文件 15 611 行 + `tests/perms.rs` 540 行，208 个测试）。只读，未改任何代码或数据。
结论一句话：**逻辑层比预期干净（判定/解析/会话机已是纯函数），堵点在"宽度探测"与"4 套答题循环"这两处，而不是"输出写 stdout"。**

---

## 1. 入口与分发

没有 clap。命令表就是 `HELP` 常量（`main.rs:7-34`），分发是手写 `match cmd`（`main.rs:161-269`），参数解析散在 `parse_wrong_args`（366）/`parse_practice_args`（493）/`parse_drill_args`（585）/`random::parse_args`（`random.rs:57`）。

**启动序列全部内联在 `main()` 里，共约 100 行**（`main.rs:39-134`）：`Config::from_env`（39）→ 无凭据就地登录引导（39-92，直接读 stdin）→ 颜色开关（95-99）→ `db::connect`（101）→ 打印横幅与 HELP（100-112）→ `close_stale_sessions`（119）→ 装 SIGINT（132）→ 起 stdin 线程（134）。**没有任何可复用的 `boot()`**；TUI 要复用它，必须先把这段（尤其 39-92 的交互式登录）拆成函数。

**登录/权限在哪一层拦截**：CLI 层**没有**运行时权限门。`perms.rs` 只产出 SQL（`perms.rs:86` 的 `MIGRATION_SQL`，全 crate 唯一调用点是 `migrate.rs:72`），真正拦截在 SurrealDB 的表级 `PERMISSIONS`。CLI 的"门"只有两道：`config::from_env`（`config.rs:141`）与 `db::connect` 里的 `signin`（`db.rs:48-104`，root / record / database 三种通道）。

**连接形态**：`Db { inner: Surreal<Any> }`（`db.rs:12-14`），**不 derive `Clone`**，`client()` 是 `pub(crate)`（`db.rs:298`），`from_client` 是 `#[cfg(test)]`（`db.rs:292-295`）。因此同包内的第二个 bin（如 `src/bin/shuati-tui.rs`）**拿不到裸连接**——它只能用 `Db` 上那 9 个 `pub async fn`（`db.rs:289` 起）和各模块的 `flow`。这条决定了 TUI 写成"新 crate"还是"lib 内新模块"，必须动手前定。

`#[tokio::main]`（`main.rs:36`）用的是 multi-thread（`Cargo.toml` 里 tokio 只开 `macros` + `rt-multi-thread`）。

---

## 2. 输出层：ui.rs / render.rs

`ui.rs` 是**混合 API**，必须分两类看：

- **纯字符串（14 个，可被 TUI 直接复用）**：`paint`:88、`bar`:192、`bar_tone`:202、`badge`:215、`status_line`:246、`rule_line`:132、`fmt_clock`:418、`pct`:431、`display_width`:441、`pad_display`:448、`pad_display_right`:457、`type_label`:255、`stem_preview`:272、`format_answer`:330。
- **直写 sink（7 个，签名 `&mut impl Write`）**：`rule`:172、`section`:178、`kv`:187、`bar_list`:222、`show_question`:285、`show_verdict`:350、`summary_card`:377。

**关键判断：直写函数不是"写 stdout"。** 它们写的是调用方传进来的 `impl Write`；全 crate 有 74 个 `out: &mut impl Write` 参数、业务输出无一处直接 `println!`（只有 `main.rs:100/103/107/112` 的启动横幅）。所以它们**对 TUI 是可复用的，但只能当"整块文本"复用**：产出的是带裸 ANSI SGR（`ui.rs:40-53`）和硬 `\n` 的字节流，不是带样式的 span 序列。实证：单元测试已经在用 `&mut Vec<u8>` 作 sink 驱动 `show_question`/`show_verdict`/`summary_card`（`ui.rs:541-548`、`574-585`、`662-663`）。

**热点调用点**（`ui::` 共 266 处、18 个不同函数）：`ui::paint` **90 处**（paper 19 / login 17 / stats 16 / main 14 / note 5 / migrate 5 / dup 5 …），`pad_display_right` 15、`rule` 10、`pad_display` 10、`section` 9、`show_question` 5、`show_verdict` 4、`summary_card` 1。

**真正的复用障碍是三条硬编码，不是 I/O**：

1. **宽度**：`terminal_width()`（`ui.rs:104`）走 `ioctl(STDOUT_FILENO)`（`ui.rs:114`），**无视调用方传入的 sink**，且钳在 `[24,120]`（`ui.rs:109/115/122`）。嵌进 TUI 面板时它量的是整终端，120 上限还会把宽屏截死。唯一绕法是预设 `SHUATI_WIDTH`（`ui.rs:105-110`）——进程级 env，一进程只有一个值。
2. **颜色**：`paint` 直接拼 SGR（`ui.rs:88-93`）；`set_color_override`（`ui.rs:79`）只有"关掉"语义，没有"给我结构化样式"。
3. **换行**：7 个直写函数自带 `writeln!` 与行内缩进，没有"按给定宽度折行"的能力；而 `html_to_text` 会把所有空白折叠成单空格（`render.rs:85-87`），全屏题面得自己重排。

`render.rs` 是纯函数 `html_to_text(&str) -> String`（`render.rs:3`），零 I/O、零状态 → **100% 可复用**；唯一缺口是丢段落结构（`render.rs:85-87`），需要段落保真的题面得加 `html_to_paragraphs`。

**改造前先收的重复与死码**：`thousands` 三份（`paper.rs:149` / `random.rs:190` / `stats.rs:156`）、`fmt_clock` 三份（`ui.rs:418` / `paper.rs:138` / `random.rs:210`）、`section` 两份（`ui.rs:178` / `stats.rs:523`）、`stem_preview`(`ui.rs:272`)+`preview_chars`(`paper.rs:166`)+`preview`(`note.rs:311`) 三份近似。死码：`ui::kv`:187 与 `ui::status_line`:246 全 crate 零调用（`login.rs:418` 用的是同名局部闭包），`domain::chosen_texts`(`domain.rs:51`) 只有测试用。

---

## 3. 交互层：4 套答题循环与输入

**输入是行读取，全程 cooked mode**：`spawn_stdin`（`input.rs:95-118`）开一个 OS 线程 `read_line` 经 mpsc 送行；主线程侧 `InterruptibleReader::read`（`input.rs:141-171`）用 `recv_timeout(100 ms)`（`input.rs:23/158`）轮询中断位。没有 raw mode、没有逐键事件。

**中断**：`libc::signal(SIGINT)`（`input.rs:85-90`）→ 处理器只置位+计数（`input.rs:74-81`）；第一次置位让读取端**返回 EOF**（`input.rs:153-157`），第二次 `_exit(130)`（`input.rs:79`）。设计意图写得很明确：**所有流程不为"中断"写新分支，复用 EOF 分支**（`input.rs:11-15`）。

**状态机已经抽出来了**：`domain.rs` 开篇即声明"全部纯内存，可单测"（`domain.rs:1`）——`AnswerInput`(8)、`parse_answer_input`(16)、`grade`(44)、`Session`(95)/`advance`(126)/`quit`(143) 原封不动可被 TUI 复用。

**但循环没有抽，一套 4 份**：

| # | 循环 | 行数 | 复用面 |
|---|---|---|---|
| 1 | `drill::run_questions` `drill.rs:25-133` | 93 | practice(`main.rs:571`)、drill(`main.rs:634`)、复盘重练(`paper.rs:982`) 三处共用 |
| 2 | `review::flow_on` `review.rs:555-674` | 120 | 仅 review |
| 3 | `random::flow` `random.rs:444-589` | 146 | 双层循环（外层换题 487、内层重问 511） |
| 4 | `paper::run_session` `paper.rs:1047-1127` | 81 | 起卷与续刷共用 |

**交织程度：是交替 await，不是不可分的扭结。** 以 drill 为例，一题顺序为 `show_question`(63) → 写提示+flush(64-65) → `read_line`(69) → 元命令分叉(88) → 解析(91) → `record_attempt`(111) → `on_practice_answer`(114) → `show_verdict`(115) → `session.advance`(116)；每个 `await` 之间只动 `session` 的 4 个字段。**所以可以抽成 ViewModel**：把"输入一行文本"换成"输入一个 Command 枚举"，把 `writeln!` 换成"返回一个 Render 值"，4 个循环能收敛成 1 个。拦路的是下面 4 处**语义分歧**，不是 I/O：

1. **收尾状态**：drill 的 EOF/q → `abandoned`（`drill.rs:72/93`）；paper 的 EOF/q → 只 `persist_progress`、会话保持 `active`（`paper.rs:1076-1088`）；random 的 EOF/q → `finished`（`random.rs:568`）。
2. **SM-2 写入时机**：drill 每题都写（`drill.rs:114`）；random 每题都写（`random.rs:544`）；paper **只在答错时写**（`paper.rs:1112-1115`）；review 用用户选的档位显式写（`review.rs:638`）。
3. **反馈先后**：review 先 `show_verdict`(620) 再落库(626-638)；drill 反过来，先落库(111/114) 再 `show_verdict`(115)——后者一题的判分反馈被 3 次 DB 往返挡住，TUI 里就是"回车后卡一下"。
4. **四档反馈**：只有 review 有 `ask_grade`（`review.rs:729-758`，阻塞读、回车取建议档）；其余三处用 `auto_grade(correct)`（`review.rs:226`）。

**输入层的真实工作量**：不是"换个读法"，而是把 `&mut impl BufRead` 从 17 个函数里全部摘掉（drill 1 / login 5 / main 2 / paper 4 / random 1 / review 4），它是当前所有流程的统一传输层。

---

## 4. 数据层：一次答题的往返账单

**抽题在开局一次完成**，这是最重要的有利事实：practice 用 `pick_questions`（`db.rs:335-383`）一次取完，之后题目随 `&[Question]` 传入 drill，逐题零读取；random 一次 `candidate_ids`（`random.rs:468`）；paper 在 session 里存 `questions: [RecordId]` 逐题 `db.question()`（`paper.rs:1058`）；review 一次 `due_items_on`（`review.rs:371-383`）逐题 `question_on`（`review.rs:595`）。

**一次作答的往返（已逐条按代码数过）**：

| 循环 | 每题读 | 每题写 | 往返 | 证据 |
|---|---|---|---|---|
| drill/practice | 0 | attempt + review_item(SELECT+UPSERT) | 3 | `drill.rs:111,114` → `review.rs:416,424` |
| random | 1 | attempt + review_item×2 + session | 5 | `random.rs:498,531,544,545` |
| paper | 1 | attempt + [仅错时 review_item×2] + session | 3–5 | `paper.rs:1058,1100,1114,1122` |
| review | 1 | attempt + review_item×2 + session cursor | 5 | `review.rs:595,626,638,647` |

**耗时点**：① `review_item` 的 UPSERT 前必然先 SELECT（`review.rs:409-441`，416 读 / 424 写）——可合并的 read-then-write；② `pick_questions` 的 `id NOT IN (SELECT VALUE question FROM attempt)`（`db.rs:335` 起 All 分支）是全表反连接；③ `search_on` 是 `SELECT * FROM question` + `string::contains` 全扫（`search.rs`），而 `question` 表**没有任何全文索引**，迁移里只有 `idx_question_hash/module/weight`（`0001_baseline.surql:53-55`）。

**stats 的形状（全屏仪表盘的主成本）**：`flow_on`（`stats.rs:475-516`）**串行 6 次查询**，且是"全量拉回、本地聚合"：`fetch_attempts_on` 拉 200 天全部 attempt（`stats.rs:380-391`，`FETCH_DAYS=200` 在 `stats.rs:65`）；`fetch_review_rows_on` 拉**全部** review_item（`stats.rs:394-401`，注释自称"条数对个人量级不构成压力"）；`fetch_finished_papers_on` 拉全部已交卷会话（429-439）；`fetch_image_counts_on` 一次 GROUP ALL（404-427）；`fetch_modules_on` 两次，第二次把**所有 attempt 的 question id 数组** bind 进 `id IN $ids`（491、509 → 442-460）。没有任何 `tokio::join!`——全 crate 只有 1 处 `tokio::time::sleep`（`sync.rs:834`，测试里），无 `join!`/`select!`/`spawn`（除 stdin 线程）。

---

## 5. 逐命令结论表

| 命令 | 实现 | TUI 化需要什么 | 判定 |
|---|---|---|---|
| `stats` | `stats.rs:467` | 6 个 fetch 拆开并发 + 缓存；12 个 `write_*` 已是纯 sink | **需改 DB 访问方式**后复用 |
| `practice` / `drill` / `wrong -r` / 复盘重练 | `drill.rs:25` | 拆循环（3 入口共用 1 个循环，性价比最高） | **需拆状态机** |
| `review` | `review.rs:555` | 同上 + 四档反馈由"读一行"改"按键/选择" | **需拆状态机** |
| `random` | `random.rs:444` | 同上 + 内外层循环合并 | **需拆状态机** |
| `paper` / `resume` | `paper.rs:1047` | 同上 + 断点续刷语义（主动保存、保持 active）不能丢 | **需拆状态机** |
| `papers` / `papers build` | `paper.rs:461`/`347` | 纯 sink + 一次查询 | **纯展示可复用** |
| `modules` / `notes` / `fav` | `main.rs:322` / `note.rs:99` | 纯 sink | **纯展示可复用** |
| `search` | `search.rs:97` | 纯 sink；但无索引全表扫 | **保持子命令不动**（TUI 做即时搜索前先加索引） |
| `dups`/`sync`/`migrate`/`retag`/`whoami`/`logout`/`guide` | `dup.rs:323`/`sync.rs:406`/`migrate.rs:127`/`retag.rs:111`/`login.rs:413,390`/`main.rs:316` | 一次性报表，纯 sink | **保持子命令不动** |
| `login` / `register` | `login.rs:143`/`254` | 阻塞读 stdin 的向导 + verify 闭包 | **保持子命令不动** |

---

## 6. 五个最大风险

1. **宽度与终端的单一所有权（最高）**。`terminal_width()`（`ui.rs:104`）读 `STDOUT_FILENO` 且钳 120，把现有渲染函数塞进 TUI 面板时画出的框线宽度与面板无关；`SHUATI_WIDTH` 是进程级 env（`ui.rs:105`），一进程只能一个值 → 多面板布局立刻失效。附带`is_wide`（`ui.rs:466-484`）是手写区间表，若引入 ratatui 会与 `unicode-width` 形成两套口径，emoji/组合字符必然对不上，而 `display_width` 被 16 个 `ui.rs` 测试锁着。
2. **4 套循环的语义分歧**。收尾状态、SM-2 写入时机、反馈先后各不相同（见 §3）。合并时任何一条被"顺手统一"就是静默行为变更，而 208 个测试里有一批正是锁这些的（如 `drill.rs:268-310` 锁 `abandoned`）。风险不在改不动，在改到一半"看起来一样"。
3. **阻塞 I/O 跑在 async 里**。`read_line` 在 `async fn` 中，底层 `recv_timeout` 轮询（`input.rs:158`）会**阻塞一个 tokio worker**；现在靠 multi-thread + 全流程串行侥幸成立。另 `block_in_place` 用在注册流程（`main.rs:69/252`），**current_thread 运行时下会 panic**——TUI 走"单线程事件循环"这条简化路被现有代码堵住。
4. **`panic = "abort"`**（根 `Cargo.toml` 的 `[profile.release]`）。进入 alternate screen / raw mode 后 panic，靠 `Drop` 恢复终端的写法一律不执行，只剩 panic hook 可用。且现有 SIGINT 是 `libc::signal` + `_exit(130)`（`input.rs:74-81`），**与 crossterm 事件循环是两套中断模型**，必须二者择一，否则 TUI 里第二次 Ctrl-C 会直接 `_exit` 而不恢复终端。
5. **依赖与 API 边界**。现在零终端依赖（只有 `libc`，无 crossterm/ratatui/unicode-width）；`Db` 不 `Clone`、`client()` 是 `pub(crate)`、`from_client` 只在 `cfg(test)`——同包第二个 bin 拿不到连接。这不是难题，但它决定 TUI 落在"新 crate"还是"lib 内新模块"，且必须在动手前定。

---

## 7. 最小可行改造路径

**先做 `stats` 仪表盘**，理由是它同时满足"纯展示、无输入、无会话、只读"：12 个 `write_*` 函数（`stats.rs:497-514`）已经按区块切好，天然对应 TUI 的 Block；它不碰风险 2、3，失败可无缝回退到现有行内输出。三步，每步可独立提交：

1. **解宽度**：`rule_line`/`show_question` 已收显式 width（`ui.rs:132/312`），把 `rule`(172)/`section`(178)/`bar_list`(222) 补齐，`terminal_width()` 降级为"默认值来源"。现有 `rule_line` 的任意宽度降级测试（`ui.rs:625-648`）可直接验证。
2. **解并发**：把 `flow_on` 的 6 次串行查询改成 `tokio::join!`，并把 200 天窗口与大数组 `IN $ids` 改成只取所需字段 / 分页。纯数据层改动；注意 `tokio` 需显式补 `time` feature（当前 manifest 只有 `macros` + `rt-multi-thread`，`tokio::time` 仅在 `sync.rs:834` 的测试里靠特性合并侥幸可用）。
3. **只在这一屏上做 TUI**：`stats` 变单屏（Q 退出 / R 刷新），渲染仍复用现有 `write_*` 写进 `Vec<u8>` 再贴进滚动区——因为第 1 步已解掉宽度。

**第二屏才是 practice**：3 个入口共用 `drill::run_questions`（`drill.rs:25`，被 `main.rs:571/634` 与 `paper.rs:982` 调用），把这一个循环改成 `Command/Event` 可覆盖 practice / drill / 复盘重练三条路径。review / random / paper 三个循环留到第三阶段，且必须逐条保留 §3 的四处语义分歧。

**最大的坑不是状态机，是"终端所有权"**。`terminal_width()` 走 `ioctl(STDOUT_FILENO)`（`ui.rs:114`）意味着渲染层假设"终端只有 stdout 一个"；`input.rs` 的 SIGINT/EOF 模型假设"进程内只有一个读端"。这两条假设在 TUI 里同时失效：一个进程要同时拥有 stdin 原始模式、stdout 备用屏幕、以及一个**可传参的渲染宽度**。所以第一屏真正的门槛是把 `terminal_width()` 从"全局探测"改成"显式传递"——这步不做，后面每一屏都要在 `SHUATI_WIDTH` 上打补丁。
