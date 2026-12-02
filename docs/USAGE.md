# 使用手册

面向"日常刷题"的实际用法。命令细节看 `shuati help` 或 [README](../README.md)；
这里讲**第一次怎么开起来、每天怎么用、出问题怎么查**。

---

## 1. 五分钟开起来

```bash
cargo build -p shuati-cli            # 或 cargo install --path crates/shuati-cli
./target/debug/shuati login          # 交互式登录（见下）
./target/debug/shuati whoami          # 确认身份
./target/debug/shuati stats           # 看一眼题库和今天的状态
./target/debug/shuati practice 常识判断 10
```

### 多用户：注册 / 登录

一个库可以多人用，各刷各的。**注册**（第一次用、或想给自己开个账号）：

```bash
./target/debug/shuati register
```

依次填：地址 / namespace / database / **access 方法名** / 用户名 / 密码 / 再输一次。

> **access 方法名不是用户名。** 它是库里 `DEFINE ACCESS` 定义的名字，本项目叫 `account`——
> 这一项**直接回车**就行；用户名在下一项填。填错会报 `The access method does not exist`。
注册成功会顺手验证一次登录，然后把凭据写到本机。首次运行时（本机没有凭据）CLI 会直接
进入这个引导——第一条输入 `r` 就是注册，直接回车则是登录。

**已有账号**用 `login`；`whoami` 看当前是谁；`logout` 清掉本机凭据。

隔离范围：作答记录、复习进度、错题本、笔记、设备登记——每张表都带 `owner`，
权限表达式是 `owner = $auth.id`，所以别人的行你既读不到也改不了。
题库（`question`）、套卷（`exam_paper`）是所有人共享的只读内容；迁移、导入、`retag`、
`papers build` 这类写内容的操作只有 root 能做。

### 登录（只需一次）

`login` 会依次问：连接地址、namespace、database、用户名、认证方式（root/database）、密码。
**验证通过才落盘**，存到 `~/.config/shuati/credentials.env`（权限 600，内容是 `SHUATI_DB_*` 赋值）。

```
登录 ──────────────────────────────────────────── 写本机凭据
  凭据存到 ~/.config/shuati/credentials.env（600），环境变量仍可覆盖
  连接地址 [ws://127.0.0.1:8000]:
  namespace [shuati]:
  database [main]:
  用户名: me
  认证方式（root/database） [root]:
  密码（不回显）:
  验证连接… 通过
已保存到 /Users/you/.config/shuati/credentials.env
```

- 密码在终端里不回显；在管道/CI 里没有 TTY 时会退回普通读入（会回显），建议改用环境变量。
- `whoami` 看当前身份与**凭据来源**（环境变量 / 凭据文件）。
- `logout` 删掉本机凭据；之后需要环境变量或重新 `login`。

### 优先级

进程环境变量 > `.env`（当前目录或 `~/.config/shuati/.env`）> `credentials.env`。
所以：本机 `login` 一次就够，CI/临时覆盖用环境变量，互不打扰。

```bash
SHUATI_DB_USER=me SHUATI_DB_PASS=... ./target/debug/shuati stats   # 临时覆盖
```

| 变量 | 默认 |
|---|---|
| `SHUATI_DB_URL` | `ws://127.0.0.1:8000` |
| `SHUATI_DB_NS` / `SHUATI_DB_DB` | `shuati` / `main` |
| `SHUATI_DB_USER` / `SHUATI_DB_PASS` | 必填（或用 `login` 保存） |
| `SHUATI_DB_AUTH` | `root` / `database` / `record`（多用户默认） |
| `SHUATI_DB_ACCESS` | `account`（record access 的名字） |
| `SHUATI_DEVICE_ID` | 本机 hostname |
| `SHUATI_COLOR` | `always` / `never`，覆盖自动探测 |
| `SHUATI_WIDTH` | 显式指定排版宽度（tmux popup、窄屏） |

---

## 2. 每天怎么用

### 四种作答模式

| 想干什么 | 命令 | 特点 |
|---|---|---|
| 按模块刷 | `practice 常识判断 10` | 权重随机；先出没做过的 |
| 只补新题 | `practice all 20 --new` | 跨模块、只出没做过的 |
| 只清错题 | `practice all 20 --wrong` | 只出错题本里的 |
| 随便刷 | `random` / `random -i` | 全库随机、无限；`-i` 才纳入含图题 |
| 模拟考试 | `paper 12` | 先 `papers` 看列表；计时 + 交卷报告 + 可续 |
| 按记忆曲线复习 | `review` | 到期队列，四档反馈 |

答题时通用按键：**`s` 跳过、`q` 退出、`f` 收藏、`n 文本` 记笔记**（`n` 单独输入=清空）。

复习模式判分后会多问一行反馈：`a`(again) / `h`(hard) / `g`(good) / `e`(easy)，**回车取建议档**
（答对 good、答错 again）。`good` 在学习阶段会直接毕业到 1 天，答错会打回 10 分钟。

### 套卷与复盘

```bash
papers                     # 卷列表（序号用于 paper <序号>）
papers build               # 题库变了以后重新生成套卷（幂等）
paper 12                   # 开卷：计时、逐题、交卷报告；q 保存进度
resume                     # 续刷（resume <序号>）；resume <序号> drop 放弃
papers review 12           # 回看这卷最近一次交卷的错题复盘
```

复盘里可以直接输入**题号重练一题**、输入 `all` 把整卷错题一次练完、或用 `3,7` 挑几题。

### 错题与记录

```bash
wrong                      # 错题本（多模块时带分布条）
wrong 常识判断              # 只看这个模块
wrong -r 数量关系           # 只重练该模块错题
notes / fav                # 收藏与笔记
search 洲际导弹             # 题干+标签检索（-o 连选项一起扫，慢一些）
drill 洲际导弹 5            # 把检索结果直接开成练习
```

---

## 3. 看懂统计

`stats` 一份面板看完：题库规模与含图题、近 24 小时 / 近 7 日作答、复习面板（到期 / 学习中 /
复习中 / 已毕业 / 挂起 / 平均 ease）、错题本按模块分布、已交卷套卷、连续刷题天数、近 7 日火花线、
近 6 个月「题量 + 正确率」双条、以及**模块 × 月份热力表**（`·` 无 / `░▒▓█` 由少到多）。

---

## 4. 多设备与维护

```bash
sync                       # 登记本机 + 跨设备增量报告 + 数据体检
sync devices / sync status # 只看设备 / 只看游标
dups                       # 题库疑似重复题的合并计划（只出计划，不改库）
migrate status             # schema 迁移状态；migrate 应用待应用迁移
retag                      # 回填「含图」标签（预览）；retag apply 执行
```

> 换个设备：`git clone` + `cargo build` + `login`，数据在库里，`sync` 能看到别的设备的写入。
> 同步只做"记账 + 报告"，**不做离线合并**（设计如此：确定性 id + append-only + LWW 已在库层面消化冲突）。

---

## 5. 显示与中断

- **颜色**：非终端 / `NO_COLOR` / `TERM=dumb` 自动关；`SHUATI_COLOR=always|never` 强制。
  管道里给 `less -R` 也能着色。
- **tmux**：宽度每次渲染重取，竖分屏/拉伸窗口立即跟随；窄面板会自动丢右侧信息、截断标题，不折行。
- **中断**：`Ctrl-C` 第一次优雅收尾（练习/复习记 `abandoned`、套卷存进度），第二次强退。
  意外退出（`kill -9`、断电）下次启动会自动把本设备、非套卷、闲置 30 分钟以上的会话收尾并回填计数。

---

## 6. 常见问题

| 现象 | 原因 / 处理 |
|---|---|
| `配置错误：缺少必填环境变量` | 没 `login` 也没设环境变量；跑 `login` 或导出 `SHUATI_DB_USER/PASS` |
| `认证失败（检查 SHUATI_DB_USER / SHUATI_DB_PASS）` | 账号密码错；或受限账号忘了 `SHUATI_DB_AUTH=database` |
| `record 账号登录失败` | 用户还没注册（先 `register`）、或 0004 迁移没应用（root 跑 `migrate`） |
| `The access method does not exist` | access 方法名填错（通常是填成了用户名）：回车用默认 `account` |
| 注册时报「用户名可能已存在」 | 换个名字；同名用户只能登录不能重复注册 |
| `problem with authentication`（HTTP/数据库账号） | database 账号只能走 WebSocket `signin(Database)`；CLI 已处理，别用 curl Basic 认证 |
| 复习队列一直是 0 | 只有"答错过"的题会进调度；或都还没到期（`due_at` 在未来） |
| 随机模式跳过很多题 | 含图题默认跳过（终端渲染不了图）；`random -i` 纳入 |
| 题目里出现 `[图: images/...]` | 终端不显示图片，按路径自行打开 |
| 套卷会话一直出现在 `resume` | 套卷不会被自动收尾（要能续刷）；不需要就 `resume <序号> drop` |
| 构建报 `No space left on device` | `target/` 太大；`cargo clean -p shuati-cli` 后重编 |

---

## 7. 数据在哪

| 东西 | 位置 |
|---|---|
| 凭据 | `~/.config/shuati/credentials.env`（600） |
| 可选 `.env` | `./.env` 或 `~/.config/shuati/.env` |
| 题库 / 套卷 / 作答 / 复习 / 笔记 / 同步 | 远端 SurrealDB（`shuati/main`），见 [migrations](../migrations/README.md) |
| schema 版本 | `meta:schema_version`（当前 4） |
| 重复题报告 | `dups json <路径>` 导出 JSON |

> 题库是**只读内容**（导入器写、CLI 只读）；你的作答、复习状态、笔记都在用户数据表里，
> 换机器不丢——只要连的是同一个库。
