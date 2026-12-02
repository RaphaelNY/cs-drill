# sofka 设计语言拆解简报

> 取材基线：`nklmilojevic/sofka` main `4d3e2a80a624`（站点标注 v0.31.12）。源码经 `curl raw.githubusercontent.com` 逐文件读取，`文件:行号`均为该提交下的实际位置，不凭印象。
> 视觉佐证：官网 https://sofka.rs 的真机帧截图 4 张，见 `docs/research/sofka-refs/`（01 解释视图、02 pulse 仪表盘、03 资源表、04 浮动操作菜单）。
> 阅读方式：每节先给「sofka 的机制（含证据）」，再给「shuati 里对应怎么做」。

---

## 0. 结论先行

sofka 看起来像应用而不像终端打印，根因只有一条：**它每帧重画一块固定布局的缓冲区，而不是往 stdout 追加文本**。其余所有观感（整齐的列、常驻的头部、选中的色条、不闪烁的更新）都是这条决定的副产品。shuati 现在恰好是后者：`ui.rs` 里 `rule` / `section` / `kv` 全部吃 `out: &mut impl Write` 直接写（`crates/shuati-cli/src/ui.rs:172-192`），宽度靠 `terminal_width()` 现取（`ui.rs:104`）。因此复刻 sofka 的本质不是抄配色，而是把「字符串拼装 + 追加」换成「布局矩形 + 缓冲区重绘」。

---

## 1. 屏幕分区：三层纵切，靠边框分隔而不是分隔线

sofka 的根布局是三条 `Constraint`：头部固定 `Length(7)`（紧凑模式 `1`，隐藏 `0`）、主体 `Min(3)`、可选的输入提示行 `Length(1)`、状态行 `Length(1)`（`src/ui/mod.rs:198-223`）。注意两个设计判断：

1. **头部给 7 行而不是 2 行**。这 7 行里装的是 5 条键值信息（Context / Cluster / Namespace / Resource / Count）加右侧 3 列×最多 5 行的按资源类型变化的快捷键提示（`src/ui/header.rs:68-217`）。信息是常驻的，不需要 `:info` 之类的命令去查。
2. **区块之间只有边框，没有分隔线**。头部是圆角框 `BorderType::Rounded` + 边框标题（`header.rs:129-141`），主体表格也是圆角框 + 标题（`src/ui/table.rs:573-577`），表头行下面**不画横线**，表头就是第 0 行（`table.rs:735-747`）。两条线并存会立刻显得廉价。

主体是**单栏 + 全屏下钻**：`Mode::Detail` 直接替换整个 body（`src/ui/mod.rs:234-241`），不做列表/详情左右分栏。真正用双栏的只有 PVC 浏览器，且是严格的 `Percentage(50)/Percentage(50)`（`src/ui/document.rs:931-936`）；仪表盘是 2 行×3 列的瓦片网格（`document.rs:1166-1189`）。

**→ shuati 怎么做**：练习页定成四段——题面区 `Min(0)` 可伸展、选项/答案区按条目数 `Length`、答案输入条 `Length(1)`、状态条 `Length(1)`。不要做左右分栏（题干本来就长，分栏必然折行）。统计页照 pulse 的 2×3 瓦片：正确率、今日题量、待复习、连续天数、题库分布、错题 top3。外层统一圆角框，内部**禁止**再叠 `rule_line` 横线——现在 `ui.rs:132` 的 `rule_line` 保留给「框外的整页分区」，框内换成空行留白。

---

## 2. 组件层：表格是主角，选中行是唯一的强对比

- **表头**：黄色、非加粗（`src/theme.rs:637-639`）。刻意不用 bold，把加粗额度留给选中行。
- **选中行**：`lavender` 背景 + `base` 前景 + 加粗（`theme.rs:646-651`），整行刷底（`table.rs:747`），并在最左侧覆盖 2 格 `▌ ` 标记（`table.rs:749`）。另有一档可选 `CursorStyle::Tint`：底色 `base` 向 `lavender` 混 20%，**不覆盖前景色**，让行级状态色、过滤器高亮在光标行上仍然可见（`theme.rs:652-676`）。
- **列宽是规则表，不是平均分**：`NAME` 权重 6、`NAMESPACE` 2、`AGE` 上限 7、`CPU`/`MEM` 固定 8 格——注释写明「易变数字固定宽，一次指标刷新不会让整张表回流」（`table.rs:314-338`）。预算扣除也显式算：宽 − 2（边框）− 2（高亮符号）− 2×(列数−1)（`table.rs:346-354`）。
- **滚动条画在边框上**，占边框格子，不额外占列（`src/ui/mod.rs:429-470`），且滚动停止 700ms 后自动隐藏（`docs/features.md`「Scroll position」）。
- **浮层用 `Clear` 先擦再画**，并在开启皮肤背景时补刷底色，避免「透明洞」（`src/ui/popups.rs:1452-1466`）。

**→ shuati 怎么做**：题库/错题列表用三列——题面 `Flex`、标签 `Cap`、正确率 `Exact(7)`。正确率固定宽是刚需：每做一题都会变，浮动宽会让表格每帧抖一下。选中行整行刷背景 + `▌ ` 标记，不要只给文字上色（`ui.rs:88` 的 `paint` 只能改文字，够不到整行，这就是必须换渲染层的原因）。

---

## 3. 状态栏、提示条、命令面板、过滤器：**一行只干一件事**

sofka 把「提示」拆成三个不同位置，各司其职：

- **头部右侧**：按当前资源类型变化的**上下文动词**，固定 46 列、3 列各 16/13/13（`header.rs:21-26`），内容由 `header_hints()` 按 `kind_plural` 分派（`header.rs:481-540`）。进入全屏文档视图时返回空（`header.rs:486-500`）——**不显示当前按不到的键**。
- **底部单行**：随模式切换形态。`: ` 命令、`/` 过滤器、确认提示（黄色）、否则退化为导航提示（dim）（`header.rs:1101-1160`）。过滤器**内联**在这一行，出错时直接在行尾追加红色 `✗ {err}`（`header.rs:1121-1140`），不弹框、不中断输入。
- **状态行另一行**：左侧 flash 消息（出错转红），右侧固定 12 列的同步指示 `● live` / `● polling` / `○ stopped` / `○ syncing` / `○ static`，颜色绿/黄/灰分层（`header.rs:1190-1214`、`1216-1258`）。它回答的是「你看到的数是不是活的」，这对刷题工具的统计页同样关键。
- **命令面板**：底部锚定的浮层，宽 `min(区宽−4, 标题宽+2)` 且不小于 46，条目按类型着色并带 `cmd`/`ns`/`ctx`/`layout` 灰标签（`popups.rs:1349-1450`）。

**→ shuati 怎么做**：底部两行——第一行**提示条**（作答中：`1-4 选择 · j/k 移动 · ? 帮助`；已判分：`enter 下一题 · e 解析 · q 退出`），第二行**状态条**（左：`已记录`/错误；右：`● 已同步`）。过滤器（`:tag`、`:due`、`:search`）全部内联在第一行，非法输入就地标红，不要开新提示行。命令面板复用 `:` 前缀，条目按「命令 / 题库 / 标签」三类着色 + 灰标签。

---

## 4. 主题系统：palette → 语义层，两层分离

- **palette 是 25 个具名色位**，用宏生成结构体，字段名同时就是配置文件里的覆盖键（`src/theme.rs:37-120`）。命名沿用 Catppuccin 的槽位（rosewater…crust），所以任何流行配色都能整表填进来。
- **17 个内置 skin** + 别名 + 大小写不敏感（`theme.rs:127-145`）。
- **明暗自动探测**走 OSC 11 背景色查询，失败（`TERM=dumb`、管道、慢 SSH）静默回退到 mocha，不阻塞不报错（`theme.rs:272-298`）。
- **语义层只暴露用途**：`title()` / `border()` / `border_focused()` / `header_row()` / `selected_row()` / `cursor_row()` / `dim()` / `accent()` / `counter()` / `mark()` / `sorter()`（`theme.rs:614-749`）。业务代码永远写 `theme::title()`，不写颜色名。
- **行级语义色** `row_color()`：错误红、过渡态 peach、已完成灰、终止中 mauve、健康蓝（`theme.rs:862-871`）；阈值越界另有 `severity_fg()`（`theme.rs:879-884`）。
- **对比度兜底**：选中已标记行时用 WCAG 对比度在 `base`/`text` 里挑更可读的前景（`theme.rs:696-727`），因为浅色 skin 下 `base` 和标记色可能撞车。

**→ shuati 怎么做**：把现有 6 档 `Tone`（`ui.rs:25-34`）扩成两层——`Palette`（约 12 色：底色/面板/边框/正文/弱化/橙绿红黄紫蓝青）× 语义函数，对外只留 `title/body/hint/ok/warn/bad/muted/border/border_focus/cursor_bg/cursor_marker`。必须补 `auto`：`NO_COLOR` 已处理（`ui.rs:59`），但没有明暗探测——用 `TERM_BACKGROUND` / OSC 11 探测，失败一律走暗色，绝不让浅色终端出现白底白字。`bad` 只给「答错」和「危险操作」，不要给「提示」用（现在 `Warn` 同时承担两者）。

---

## 5. 排版层级：靠明暗和色相分四层，不靠符号堆砌

- **文档视图标题**自带状态：`  title · /query [2/5] ` 或 `[no matches]`（`src/ui/document.rs:147-170`）——搜索位置是标题的一部分，不额外占一行。
- **内容着色**（`document.rs:171-244`）：注释 `dim`；段标题 `mauve + bold`；键 `sky`；数字 `peach`；布尔/空值 `mauve`；状态词走 `status_color`；其余 `text`。**数字单独一色**是全篇最有效的层次手段。
- **瓦片**：标签用彩色，数字用 `text`（`document.rs:1228-1252`）；gauge 三段色 绿/黄/红 + `surface0` 轨道（`document.rs:1199-1232`）。
- **空态**：一行 `dim` 提示 + **仍然画完整个框**（`document.rs:344-362`）。空表不塌陷成半截。
- **加载态**：10 帧 braille spinner，按 100ms 步进，标题里带已用秒数和截断提示（`popups.rs:40-56`）。

**→ shuati 怎么做**：题面 `body`、题干小标题 `bold`、来源/标签 `muted`、正确率与题量数字 `peach`、答错 `bad`、答对 `ok`、解析里的关键结论 `bold + ok`。空态（「今天没有到期题目」）给 `muted` 一行 + 保留框线。加载只有一处高频（抽题），用 braille spinner + 已用毫秒，超过 300ms 才显示，避免闪一下。

---

## 6. 交互模型：动作 → 作用域 → 键位，提示从同一张表生成

键位不是散落的 `match KeyCode`，而是三层：`Action` 枚举带名字和描述（`src/keymap.rs:11-30`），`Keymap` 是 `作用域 → Action → 键序列` 的 `BTreeMap`（`keymap.rs:261-266`），作用域包括 `table/detail/logs/help/confirm/command/…`（`keymap.rs:298-320`）。所有提示渲染都调 `first_label(scope, action)` 取「第一个有效绑定」（`keymap.rs:1082-1087`），**提示和手柄不可能不同步**，且键位可被配置覆盖后提示自动跟随。

guardrail 分四级，按「越强匹配优先」升级：`None`（直接执行）/ `Plain`（y/n）/ `TypeName`（输入资源名）/ `TypeContext`（输入 context 名）（`src/app/guardrails.rs:6-20`）；`deny` 和 `max_bulk` 超限直接拒绝并 flash 原因（`guardrails.rs:41-64`）。

**→ shuati 怎么做**：建一个 `Action` 表 + `scope`（`practice`/`review`/`stats`/`paper`/`confirm`），提示条从表里取。日常答题**不要**任何确认弹窗；只有「清空全部进度」「删除题库」升到 `TypeName`（输入题库名）。四档反馈（对/错/超时/跳过）用颜色 + 一行文字说明，不要用 emoji。

---

## 7. 异步更新为什么不闪烁：脏标记 + 帧节流 + 批量消费

- 事件通道容量 4096，单轮最多消费 256 条（`src/main.rs:24-27`），注释写明目的是「突发风暴不能饿死键盘和重绘」（`main.rs:1413-1416`）；`architecture.md` 补充：消息带 generation，过期流直接丢弃。
- 重绘由 `dirty` 标记驱动，16ms 帧间隔节流（`main.rs:1302-1306`、`1438-1443`）。按键立刻重绘，**但若还有排队输入就等下个 tick**（`main.rs:1170-1211`）——连按不会压垮重绘队列。
- 刷新替换内容时**按身份保留选中**；选中项消失会 flash 告知，而不是静默跳到第一行（`src/app/refresh.rs:363-410`）。
- 非主线程 panic 转成 in-app flash，只有主线程 panic 才恢复终端（`main.rs:683-702`）；终端进出用 `release`/`restore` 成对封装（`src/terminal.rs:268-289`）。另有 `--snapshot` 走 `TestBackend(120×32)` 渲一帧（`main.rs:704-717`），可做快照测试。

**→ shuati 怎么做**：单事件循环 + `dirty` 标记 + 16ms 节流；判分与写库放后台，UI 立即显示「已记录」并在状态条右侧显示同步态，不要 `await` 在渲染路径上。抽题结果回来时按题号保留当前选择。务必装 panic hook：shuati 现在裸 stdout，TUI 化后一旦 panic 不恢复终端，用户的 tmux 就会被 raw mode 绑死。

---

## 8. CJK 与宽度：sofka 的做法可以直接照搬

`src/ui/ansi.rs:13-22` 用 `unicode-segmentation` 切 grapheme、`unicode-width` 量宽，并对半角片假名浊点做补偿；单元格级切片在 grapheme 边界进行（`ansi.rs:24-60`）。`src/text.rs:11-25` 的截断**按字符数**而非字节数，测试里专门留了回归用例（`text.rs:46-56`）。shuati 现在是手写 `is_wide()` 区间表（`ui.rs:466-490`），常用 CJK 够用，但组合 emoji 会算错 1 格。

**→ shuati 怎么做**：上 `unicode-width` + `unicode-segmentation`，把 `display_width` 换成 grapheme 级；所有截断走「按显示宽度、末尾加 `…`」，并在题面折行处留 1 格余量（全角标点不能落在行首/行尾悬挂）。

---

## 9. 抄什么、不抄什么

**最值得抄的 5 条**：① 三层纵切 + 圆角框单一分隔（§1）；② palette/语义两层主题 + auto 明暗（§4）；③ 单行上下文提示条 + 双行底栏（§3）；④ 选中行整行底色 + `▌` 标记（§2）；⑤ `dirty` + 16ms 节流 + 批量消费（§7）。

**不要抄**：26 列的 ASCII 猫 logo（吃掉头部信息预算，`header.rs:193-228`）；17 个 skin（一个人用，3 个够）；k9s 全量键位表（要的是「表里取提示」这套机制，不是抄键）；按资源类型分派的长提示表（`header.rs:481-540` 近 700 行，shuati 只有 4 个视图）。

---

## 10. 落地顺序（建议）

1. 先做渲染骨架：固定布局 + 圆角框 + 只重绘不追加（改掉 `ui.rs` 里 `out.write` 的写法）——这一步做完观感就有 60%。
2. 再做 palette/语义层，替换 6 档 `Tone`；同时补 auto 明暗与 panic hook。
3. 然后表格 + 选中行 + 底部双栏条，练习页跑通。
4. 最后才是异步化、快照测试、命令面板。

前三步不依赖任何异步改造，可以在保留现有子命令的前提下先落一个 `shuati tui` 入口。
