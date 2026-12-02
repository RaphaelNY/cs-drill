# shuati · 考编刷题 CLI

> 题库、模块练习、错题本、SM-2 间隔重复、套卷，跑在终端里的本地优先刷题工具。

Rust 写的命令行程序，数据存在你自己的 SurrealDB 里。题库从 Markdown 导入，也可以完全不用现成题库——只要能生成同一份 schema，就能刷。

- 形态：纯 Rust CLI（`crates/shuati-cli`），无服务端、无前端
- 数据库：SurrealDB 4.0.x（4.0.1 实测）
- 许可：[MIT](LICENSE)
- 当前版本：v1.1.0（schema v4）

## 特性

| 能力 | 说明 |
|---|---|
| 四种作答模式 | 模块练习、全随机、套卷、SM-2 复习，入口互不打扰 |
| 间隔重复 | `again` / `hard` / `good` / `easy` 四档；学习期与复习期两套间隔策略 |
| 错题与笔记 | 答错自动入本、按模块分布、收藏与逐题笔记、整卷错题重练 |
| 统计面板 | 近 7 日火花线、月度正确率、模块 × 月份热力表、薄弱模块建议 |
| 多用户 | SurrealDB record access 注册登录，用户数据按 `owner` 行级隔离 |
| 终端适配 | CJK 显示宽度对齐、`NO_COLOR` 自动降级、tmux 窄屏逐级折行 |
| 题库管线 | Markdown → SurrealDB；内容哈希去重、跨卷合并、疑似重复检测 |
| 可迁移 schema | 版本化迁移，runner 内嵌 SQL，`migrate status` 可核对 |

## 环境要求

- **SurrealDB** 4.0.x（`surreal` 二进制，`surrealkv` 存储）——两种安装方式都需要
- **Rust** stable（`crates/*` 使用 edition 2021）——只有从源码编译才需要
- **题库数据自备**：本项目不附带任何题目、选项、解析数据，见[免责声明](#免责声明)

## 全屏界面（v1.1.0 起）

直接运行 `shuati`（或 `shuati tui`）进全屏：首页看今日 / 模块 / 本周与可续套卷，`:` 打开命令面板，`p` / `n` / `w` 看套卷 / 笔记 / 错题，`↵` 按选中模块开练。

答题四种模式都在全屏里：练习、复习（`a/h/g/e` 四档反馈）、套卷（`q` 保存并保持可续）、随机（无限模式）。`--plain` 或 `SHUATI_PLAIN=1` 强制回行内 REPL；管道场景永远走行内。

键位：`j/k` 移动 · `↵` 进入 · `esc` 返回 · `?` 帮助 · `q` 退出。

## 安装

两条路，任选一条。

### 方式一：预编译二进制（不需要 Rust）

到 [Releases](https://github.com/RaphaelNY/cs-drill/releases) 下载对应平台的压缩包：

| 平台 | 资产 |
|---|---|
| macOS（Apple Silicon，M1 及以后） | `shuati-v<版本>-aarch64-apple-darwin.tar.gz` |
| macOS（Intel） | `shuati-v<版本>-x86_64-apple-darwin.tar.gz` |
| Linux（x86_64） | `shuati-v<版本>-x86_64-unknown-linux-gnu.tar.gz` |

分不清架构就 `uname -m`：`arm64` 选 aarch64，`x86_64` 选 x86_64。

```bash
# 以 macOS Apple Silicon、v1.1.0 为例（换成你要的版本号）
curl -LO https://github.com/RaphaelNY/cs-drill/releases/download/v1.1.0/shuati-v1.1.0-aarch64-apple-darwin.tar.gz
tar -xzf shuati-v1.1.0-aarch64-apple-darwin.tar.gz
mkdir -p ~/.local/bin
mv shuati-v1.1.0-aarch64-apple-darwin/shuati ~/.local/bin/
```

确认 `~/.local/bin` 在 `PATH` 上，之后任意目录直接 `shuati`。压缩包里只有二进制、README 与 LICENSE。

> **macOS 首次运行会被 Gatekeeper 拦下**——产物未签名、未公证。放行一次即可：
> `xattr -d com.apple.quarantine ~/.local/bin/shuati`

### 方式二：从源码编译

```bash
git clone https://github.com/RaphaelNY/cs-drill.git
cd cs-drill

# 装进 ~/.cargo/bin/shuati
cargo install --path crates/shuati-cli --locked

# 或者只构建、不安装
cargo build --release -p shuati-cli --locked
./target/release/shuati
```

`cargo install` 会覆盖旧二进制并更新 `cargo install --list` 里的版本号；卸载用 `cargo uninstall shuati-cli`，不碰数据库。

## 快速开始

```bash
# 1. 建库：起 SurrealDB、应用迁移、导入题库
#    完整步骤见 docs/SETUP.md

# 2. 注册账号（首次运行会直接进登录引导；已有账号用 login）
shuati register

# 3. 看一眼题库与今天的状态
shuati stats
```

还没安装、只是想跑一下：

```bash
cargo run -p shuati-cli -- stats
```

## 常用命令

完整走查（首次配置、每天怎么用、常见问题）见 [docs/USAGE.md](docs/USAGE.md)。

```
stats                  统计面板：题库分布、作答、复习、错题、套卷、连续天数、趋势
modules                列出模块与题量
practice [模块|all] [N] [--wrong|--new]
                       模块练习（默认 10 题，按权重抽题）
random [-i] [N] [--wrong|--new]
                       全随机无限刷题（含图题默认跳过，-i 纳入）
wrong [模块|all] [N]   错题本；wrong -r 直接把错题开练
review [N]             到期复习，四档反馈
search [-o] <词> [N]   题目检索（-o 追加选项）
drill <关键词> [N]     把检索结果直接开成一场练习
papers [关键词]        套卷列表；papers build 从题库刷新套卷
paper <序号|关键词>    开始套卷（计时、逐题、交卷报告）
resume [序号]          断点续刷；resume <序号> drop 放弃
papers review <卷>     回看该卷最近一次交卷的错题
notes [N] / fav [N]    笔记与收藏列表
sync [devices|status]  设备登记、跨设备增量报告、数据体检
dups [all|json <路径>] 重复题合并计划（dry-run，不改库）
migrate [status]       schema 迁移
retag [apply]          回填「含图」标签
register / login / logout / whoami    账号与本机凭据
guide                  首次使用指引
help / quit            帮助 / 退出
```

答题时通用按键：`s` 跳过、`q` 退出、`f` 收藏、`n <文本>` 记笔记（`n` 单独输入即清空）。
复习模式判分后会多问一行：`a` / `h` / `g` / `e`，回车取建议档。

## 配置

优先级：进程环境变量 > `.env`（当前目录或 `~/.config/shuati/.env`）> `~/.config/shuati/credentials.env`（`login` 写入，权限 600）。

| 变量 | 默认 | 说明 |
|---|---|---|
| `SHUATI_DB_URL` | `ws://127.0.0.1:8000` | SurrealDB 地址（WebSocket） |
| `SHUATI_DB_NS` / `SHUATI_DB_DB` | `shuati` / `main` | namespace / database |
| `SHUATI_DB_USER` / `SHUATI_DB_PASS` | 必填 | 缺失时给出明确报错 |
| `SHUATI_DB_AUTH` | `root` | `root` / `database` / `record` |
| `SHUATI_DB_ACCESS` | `account` | record access 的名字，不是用户名 |
| `SHUATI_DEVICE_ID` | 本机 hostname | 多设备同步时的设备标识 |
| `SHUATI_COLOR` | 自动 | `always` / `never` |
| `SHUATI_WIDTH` | 终端宽度 | 显式指定排版宽度（tmux popup 等） |
| `NO_COLOR` | — | 设任意值关闭 ANSI 颜色 |

## 数据库结构

10 张表，按用途分四类：

| 类别 | 表 | 权限 |
|---|---|---|
| 内容（只读） | `question` / `exam_paper` | 已认证可读，写仅 root |
| 元数据 | `meta`（含 `meta:schema_version`） | 已认证可读，写仅 root |
| 用户数据 | `practice_session` / `attempt` / `review_item` / `note` / `sync_device` / `sync_cursor` | `WHERE owner = $auth.id` |
| 账号 | `user`（argon2 口令哈希） | `PERMISSIONS NONE`，仅 root 与 SIGNUP/SIGNIN |

- 迁移脚本在 [`migrations/shuati/`](migrations/shuati)，版本化、幂等、只增不改；规则见[迁移说明](migrations/README.md)
- 从零建库、权限画像与排错见 [docs/SETUP.md](docs/SETUP.md)
- 题库格式：`crates/importer/tests/fixtures/sample-paper.md` 是一份完整样例

## 目录

```
crates/shuati-core     题目模型、归一化哈希、嵌入库连接与 v1 schema
crates/importer        Markdown 题库解析、去重、导入报告
crates/shuati-cli      CLI：config / render / ui / domain / db / review / paper / sync
migrations/shuati      SurrealDB 版本化迁移（0001–0004）
docs/                  使用手册、建库说明、设计与实施计划
src-tauri, src, static Tauri 2 + Svelte 5 桌面壳（保留，一期不参与构建）
```

## 开发

```bash
cargo test -p shuati-cli        # 单元 + 嵌入式 SurrealDB 集成测试，不需要凭据
cargo clippy -p shuati-cli --all-targets
cargo run -p importer -- --help # 题库导入（Markdown → 本地嵌入库）
```

测试里的数据库用例跑在进程内嵌入式 SurrealDB 上（`mem://` / `surrealkv`，schema 用 `include_str!` 加载迁移原文），所以不连远端库也能验证真实 SQL。

## 已知限制

- 单实例多用户：一个库可以注册多个用户，但**没有跨实例同步**；`sync` 只做设备登记与增量报告，不做离线合并。
- 含图题在终端只显示 `[图: images/...]` 路径，不渲染图片。
- 题库导入器写的是**本地嵌入库**（`surrealkv`），不是远端地址；跨机器分发题库需自行 export / import。
- 桌面壳（Tauri + Svelte）是脚手架状态，不参与一期构建。
- **Windows 暂无预编译产物**：终端宽度实现依赖 `libc::ioctl`，需要补 `cfg(windows)` 分支后才能构建。

## 贡献

Issue 与 PR 都欢迎。提交前请：

1. `cargo test -p shuati-cli` 与 `cargo clippy` 通过；
2. 新增 schema 变更走新迁移文件，不修改已发布的迁移；
3. 不要在代码、测试或文档里写入真实服务器地址、账号、口令或任何个人数据。

## 免责声明

**请在使用或分发前阅读。**

1. **不含题库数据。** 本仓库只提供工具与数据库结构，不包含任何考试题目、选项、答案、解析或图片。数据需使用者自行准备。
2. **第三方内容。** 若使用者导入来自第三方（例如公开数据集 [`ERRRC/xingcezhenti`](https://github.com/ERRRC/xingcezhenti)）的题库，其著作权与许可由该来源决定，与本项目无关；使用者应自行确认来源许可并遵守。项目作者不对第三方内容的合法性、准确性作任何陈述或保证。
3. **答案与解析不保证正确。** 题目、答案、解析可能来自网友回忆或第三方整理，存在错漏；一切以官方发布为准。
4. **与考试机构无关。** 本项目不是任何考试机构、招录单位或培训机构的官方产品，也未获其授权或背书。
5. **无担保。** 软件按「现状」提供，不附带任何明示或暗示的担保，包括但不限于适销性、特定用途适用性与不侵权。使用本软件产生的任何后果（包括但不限于备考效果、数据丢失、凭据泄露）由使用者自行承担。
6. **合规自负。** 使用者应确保其使用方式（包括题库来源、导入、备份、多人共用）符合所在地区法律法规及第三方许可条款。
7. **无遥测。** 本程序不收集、不上报任何使用数据；所有数据只存在你配置的数据库中。

## 许可

[MIT](LICENSE)。第三方依赖各自遵循其许可（SurrealDB 服务端为 BSL 1.1，SDK/引擎为 Apache-2.0 / MIT）。

## 致谢

- [SurrealDB](https://surrealdb.com/)：文档库与 record access
- [ERRRC/xingcezhenti](https://github.com/ERRRC/xingcezhenti)：公开的行测真题 Markdown 数据集（不在本仓库分发）
- [Tauri](https://tauri.app/) / [SvelteKit](https://svelte.dev/)：桌面壳脚手架
