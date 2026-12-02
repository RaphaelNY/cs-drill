# 一期 · 纯 CLI 刷题工具设计

- 日期：2026-11-30
- 状态：实施中（用户已拍板成品形态：一期放弃 Tauri，纯 Rust CLI 快速落地）
- 关系：取代 11-27 架构文档的 P0/P1 形态（桌面壳 + 服务化推迟）；**不推翻** 11-26 设计文档与 11-27 v2 schema（远端库 7 张表已就绪，直接复用）
- 范围：M2 刷题核心（练习/判分/错题入本/基础统计），按 `migrations/shuati/0002_m2_m3_m4.surql` 写数据

## 1. 目标与约束

- 纯 Rust 单 crate（`crates/shuati-cli`），无 Tauri、无前端
- 数据库直连远端 SurrealDB（地址由 `SHUATI_DB_URL` 配置），单设备自用
- 终端交互**纯行式 REPL**：只用 stdin 行读 + stdout 打印，不用 raw mode / 方向键 TUI —— tmux、zsh、Windows cmd 下行为一致
- ANSI 颜色仅作点缀且可关（`NO_COLOR` 环境变量或 `TERM=dumb` 时禁用）

## 2. 配置

环境变量（可选 `.env` 由 dotenvy 加载，`.env` 已加入 .gitignore）：

| 变量 | 默认 |
|---|---|
| `SHUATI_DB_URL` | `ws://127.0.0.1:8000` |
| `SHUATI_DB_NS` / `SHUATI_DB_DB` | `shuati` / `main` |
| `SHUATI_DB_USER` / `SHUATI_DB_PASS` | **必填**，缺失时给出明确报错 |
| `SHUATI_DEVICE_ID` | 默认取 hostname |

## 3. 交互设计（行式命令）

```
shuati> stats            # 今日/累计：题量、正确率、模块分布
shuati> practice 常识判断 [数量]   # 开始模块练习（默认随机 10 题，顺序按模块内权重加权）
shuati> wrong            # 错题本（按 wrong_count 排序）
shuati> review           # M3 占位：列出到期复习题（当前只有 due<=now 的列表）
shuati> help / quit
```

练习内循环：

```
[3/10] 言语理解与表达 · 单选 · 出现在 3 卷
题干文本……（<img> 渲染为 [图: images/题目图/xxx.jpg]）
  A. 选项甲
  B. 选项乙
你的答案（字母，多选连写如 AC，s 跳过，q 退出）> ac
✓ 正确  用时 12s
解析：……
── 回车下一题 / q 退出 ──
```

- 判分：答案集合比较（沿用数组语义，judge/多选同一逻辑）
- 错题：判错即 upsert `review_item`（确定性 id `review_item:⟨question key⟩`，state=learning，due=明天，wrong_count+1）
- 会话：进入练习建 `practice_session(active)`，逐题写 `attempt`（seq、elapsed_ms、answered_at、device_id），退出置 `finished`/`abandoned` 并回填计数
- `review`/`wrong` 本期的定位：只读列表展示；SM-2 反馈调度是 M3

## 4. 模块划分（crates/shuati-cli）

| 模块 | 职责 | 可测性 |
|---|---|---|
| `config.rs` | 环境变量加载与校验 | 纯函数单测 |
| `render.rs` | HTML→终端文本（剥标签、img→[图]、实体解码） | 纯函数单测 |
| `domain.rs` | 判分、答案解析（输入 "AC"→["A","C"]）、练习状态机（下一题/退出/计数） | 纯函数单测（内存 Question，不碰 DB） |
| `db.rs` | 连接（any::connect + Root signin）、抽题、写 attempt/session/review_item、统计查询 | 薄层；集成测试需真实库，跳过（注明） |
| `main.rs` | REPL 循环：读行→分发→打印 | 薄层，复用 domain |

## 5. 已确认的假设

1. 远端库认证方式为用户名密码（root 或受限账号），凭据由用户在环境里提供，不进仓库
2. 一期不做套卷模式（M4）、不做复习反馈调度（M3 只列到期）、不做 `sync_device`/`sync_cursor` 登记（M4 同步时再补）——record 上仍写 `device_id`
3. Tauri/Svelte 代码保留不删（服务化方案可能复活），一期不编译进 CLI
4. 抽题策略：按模块取全部 id，本地加权随机（weight 越大越优先，未做过权重×2）；不从 SQL 层 random，便于"未做过优先"扩展
5. 图片题照常出题，终端只显示 `[图: 路径]` 占位（终端无法渲染图片；需要看图时按路径自行打开）

## 6. 验收

- `cargo test -p shuati-cli` 全绿（纯逻辑层）
- `cargo check -p shuati-cli` 通过
- 真实库冒烟：连库 → stats 有输出 → practice 3 题 → 库内 attempt+3、判错的题 review_item+1 → quit 会话 status=finished。需用户提供凭据后人工执行，或在有凭据的 shell 里由我执行
