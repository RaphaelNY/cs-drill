# 考编刷题工具 · 设计文档

- 日期：2026-11-26
- 状态：待评审
- 范围：桌面刷题应用

## 1. 背景与目标

面向职测/行测方向客观题备考的本地优先刷题工具，覆盖"练 → 判 → 错 → 复习"闭环。

**目标（Goals）**

- 行测/职测六大模块（常识判断、言语理解、判断推理、数量关系、资料分析、政治理论）的客观题刷题
- 错题自动收集 + 基于 SM-2 的间隔重复复习
- 刷题统计：正确率、进度、模块薄弱点
- 本地离线可用；VPS 上的 SurrealDB 服务端做备份与将来多设备的同步入口
- 低资源占用：Svelte 5 前端 + Rust 后端 + 嵌入式数据库

**非目标（Non-Goals，第一版不做）**

- 综应/申论等主观题
- 公基题库（时政内容时效性强，后续单独补）
- 多用户、账号体系、社交功能
- 实时协同、CRDT 级同步
- 移动端 App（Tauri 2 保留未来扩展可能，不承诺）

## 2. 技术选型

| 层 | 选型 | 理由 |
|---|---|---|
| 桌面壳 | Tauri 2 | 系统 webview，产物小、内存低；Rust 侧天然承载业务逻辑 |
| 前端 | Svelte 5 + Vite + TypeScript | 编译时框架，无运行时虚拟 DOM，包体积和内存占用最低的一档 |
| 业务核心 | Rust（Tauri commands） | 判分、SM-2、统计、同步全部在 Rust 侧，前端只做展示 |
| 本地数据库 | SurrealDB 嵌入式（`kv-surrealkv`） | 文档模型贴合题目 JSON；与 VPS 服务端同一套 SurrealQL |
| 云端 | VPS 自建 SurrealDB 服务端 | 备份 + 同步目标；将来网页版/多设备复用同一查询层 |
| 题库来源 | ERRRC/xingcezhenti（Markdown，515 套 / 58,890 题） | 开源、结构清晰、含答案与官方解析 |

许可证备注：SurrealDB 服务端 BSL 1.1（4 年后转 Apache 2.0），SDK/引擎 Apache-2.0/MIT；个人自托管使用无限制。题库数据来自第三方开源数据集，不随本仓库分发。

## 3. 总体架构

```
┌─ Tauri 桌面应用 ───────────────────────────────┐
│  Svelte 5 前端（展示 + 交互）                    │
│    ↕ Tauri commands（IPC，serde JSON）          │
│  Rust 核心                                       │
│   ├─ domain：刷题会话、判分、SM-2、统计           │
│   ├─ db：SurrealDB 嵌入式（本地库 = 主库）        │
│   └─ sync：与 VPS 服务端增量同步                  │
└──────────────┬──────────────────────────────────┘
               │ 启动时 / 手动触发的增量同步
┌──────────────▼──────────────────────────────────┐
│  VPS: SurrealDB 服务端（备份 + 未来多端入口）     │
└─────────────────────────────────────────────────┘
```

原则：

- **本地库是唯一主库**，应用离线完整可用；云端是副本。
- 前端不直连数据库，一切经过 Tauri commands。
- 题库（只读）与用户数据（读写）逻辑分离，题库升级不触碰答题记录。

## 4. 数据模型（SurrealQL schema 草案）

```sql
-- 题目（只读题库数据）
DEFINE TABLE question SCHEMAFULL;
DEFINE FIELD module     ON question TYPE string;   -- 六大模块之一
DEFINE FIELD qtype      ON question TYPE string;   -- single | multiple | judge
DEFINE FIELD stem       ON question TYPE string;   -- 题干（Markdown，保留首次导入的原文）
DEFINE FIELD options    ON question TYPE array<object>; -- [{key:"A", text:"..."}]
DEFINE FIELD answer     ON question TYPE array<string>; -- ["A"] 或 ["A","C"]
DEFINE FIELD explanation ON question TYPE option<string>;
DEFINE FIELD sources    ON question TYPE array<object>; -- 多个出处 [{year, region, paper, seq}]
DEFINE FIELD weight     ON question TYPE int;      -- 重要度权重 = len(sources)，高频考点权重高
DEFINE FIELD tags       ON question TYPE array<string>;
DEFINE FIELD images     ON question TYPE array<string>; -- 相对路径
DEFINE FIELD hash       ON question TYPE string;   -- 归一化内容哈希（见 5.4），去重判定用
DEFINE FIELD dup_candidates ON question TYPE array<record<question>>; -- 疑似重复题（模糊匹配），人工确认前不合并
DEFINE INDEX idx_question_hash ON question FIELDS hash UNIQUE;
DEFINE INDEX idx_question_module ON question FIELDS module;
DEFINE INDEX idx_question_weight ON question FIELDS weight;
```

**关于去重与权重的设计**（针对"同题多卷出现"和"哈希误判"两个问题）：

- `sources` 是数组：同一道题在国考、多省省考反复出现时，每次命中都在 `sources` 追加一条出处，而不是新建题目。
- `weight` 与 `sources` 同步维护：`weight = len(sources)`，在 N 套卷里出现过的题权重就是 N。抽题时可按权重加权（高频考点优先出现），统计页也可以单列"高频考题"榜。权重派生自数据而非手填，避免主观漂移。
- 哈希的输入是**归一化后的内容**，不是原始文本（详见 5.4 的归一化规则），以此吸收全半角、空白、选项顺序差异。
- 归一化哈希仍可能漏掉"措辞微调的同题"。这类疑似重复不自动合并，导入器把它们互相写入对方的 `dup_candidates`，在导入报告里列出，人工确认后合并（合并 = sources 归并 + weight 重算 + 被合并方删除并改写引用）。

-- 套卷元数据
DEFINE TABLE exam_paper SCHEMAFULL;
DEFINE FIELD title   ON exam_paper TYPE string;
DEFINE FIELD year    ON exam_paper TYPE int;
DEFINE FIELD region  ON exam_paper TYPE string;
DEFINE FIELD questions ON exam_paper TYPE array<record<question>>;

-- 答题记录（用户数据）
DEFINE TABLE attempt SCHEMAFULL;
DEFINE FIELD question    ON attempt TYPE record<question>;
DEFINE FIELD chosen      ON attempt TYPE array<string>;
DEFINE FIELD correct     ON attempt TYPE bool;
DEFINE FIELD elapsed_ms  ON attempt TYPE int;
DEFINE FIELD mode        ON attempt TYPE string;   -- practice | paper | review
DEFINE FIELD created_at  ON attempt TYPE datetime;
DEFINE FIELD updated_at  ON attempt TYPE datetime;
DEFINE INDEX idx_attempt_question ON attempt FIELDS question;
DEFINE INDEX idx_attempt_time ON attempt FIELDS created_at;

-- 错题复习调度（SM-2 状态，一题一条）
DEFINE TABLE review_item SCHEMAFULL;
DEFINE FIELD question     ON review_item TYPE record<question>;
DEFINE FIELD ease         ON review_item TYPE float;     -- 难度因子，初始 2.5
DEFINE FIELD interval_days ON review_item TYPE float;
DEFINE FIELD repetitions  ON review_item TYPE int;
DEFINE FIELD due_at       ON review_item TYPE datetime;
DEFINE FIELD wrong_count  ON review_item TYPE int;
DEFINE FIELD last_result  ON review_item TYPE string;    -- again | hard | good | easy
DEFINE INDEX idx_review_due ON review_item FIELDS due_at;

-- 收藏与笔记
DEFINE TABLE note SCHEMAFULL;
DEFINE FIELD question ON note TYPE record<question>;
DEFINE FIELD favorite ON note TYPE bool;
DEFINE FIELD content  ON note TYPE string;
DEFINE FIELD updated_at ON note TYPE datetime;
```

所有用户数据表带 `updated_at`，作为同步合并的依据。

## 5. 核心功能设计

### 5.1 刷题模式

- **模块练习**：按模块抽题（顺序/随机/未做过优先），即时判分并展示解析。
- **套卷模式**：按 exam_paper 整卷作答，支持计时，交卷后统一判分。
- **错题复习**：取 `due_at <= now` 的 review_item，按 SM-2 反馈更新调度。
- **收藏/笔记**：刷题页一键收藏、写笔记，可筛选复习。

### 5.2 SM-2 复习算法（Rust 实现）

- 答题结果四档自评/自动映射：again（答错）/ hard / good / easy。
- again：重置 repetitions，interval 回到 1 天；其余按 SM-2 更新 ease 与 interval。
- 首次答错的题自动创建 review_item；连续 N 次 good/easy 后可"毕业"（due_at 置远，保留历史）。
- 参数（初始 ease=2.5、最低 ease=1.3）做成常量，后续可按体验调。

### 5.3 统计

- 总刷题数、正确率、今日/本周刷题量。
- 按模块的正确率雷达，定位薄弱模块。
- 错题库存量、今日到期复习数。
- 均由 SurrealQL 聚合查询现算，不预建物化表（5.8 万题量级无性能压力）。

### 5.4 题库导入管线

- 独立 Rust CLI（workspace 成员 `crates/importer`），一次性/增量运行。
- 流程：解析 xingcezhenti 的 Markdown → 结构化题目 → **归一化** → **去重/合并** → 写入本地库。
- **归一化规则**（只用于生成 hash，不改变入库展示的原文）：
  1. Unicode NFKC 归一化（全角→半角、兼容字符折叠）；
  2. 折叠连续空白、去除首尾空白、统一换行；
  3. 题干剥离"（ ）"、"____"等填空占位符差异；
  4. 选项按**归一化后的文本排序**（与 A/B/C/D 标号解耦，吸收选项乱序差异）；
  5. hash 输入 = 归一化题干 + 排序后的归一化选项文本 + 归一化正确答案**文本**（防"同题干同选项但答案不同"的误合并）。
- **去重/合并**：hash 命中已有题目 → 不新建，向该题 `sources` 追加出处、`weight` 重算；未命中 → 新建题目。
- **疑似重复检测**：hash 未命中但题干相似度高（字符 n-gram Jaccard ≥ 阈值，初定 0.85）的题目对，互相写入 `dup_candidates` 并进导入报告，**不自动合并**，人工确认后执行合并（sources 归并、weight 重算、引用改写）。
- 图片复制到 app data 目录，`images` 字段存相对路径。
- 解析失败的题目输出到报告文件，人工抽查，不静默丢弃。
- 云端同步不搬运题库本体（体积大且只读）；云端如需题库，用同一 importer 灌一次。

### 5.5 同步（本地 ↔ VPS）

- 范围：仅用户数据（attempt / review_item / note），不题库。
- 触发：应用启动时 + 手动按钮；失败静默降级为离线模式，不阻塞刷题。
- 协议：按 `updated_at` 双向增量拉取，冲突时"后写胜出"（单用户场景足够）。
- 删除：v1 不做物理删除（笔记清空即内容为空字符串），避免墓碑机制。
- 认证：VPS 实例开账号密码 + TLS；凭据存系统 keychain（`keyring` crate），不进配置文件。

## 6. 工程结构（规划）

```
training/
├── docs/plan/                 # 计划与设计文档
├── src/                       # Svelte 5 前端
├── src-tauri/                 # Tauri 壳 + commands
├── crates/
│   ├── core/                  # 领域逻辑：判分、SM-2、统计、同步（纯 Rust，可单测）
│   └── importer/              # 题库导入 CLI
└── data/                      # 题库源文件（git 忽略，本地放置）
```

`crates/core` 不依赖 Tauri，领域逻辑全部可脱离桌面壳单测；`src-tauri` 只做 IPC 适配。

## 7. 错误处理与测试

- Rust 侧统一 `thiserror` 错误类型，IPC 边界序列化为 `{ code, message }`；前端按 code 展示友好提示。
- 数据库迁移：启动时执行幂等的 `DEFINE ... IF NOT EXISTS` 脚本，版本号记录在 meta 表。
- 测试策略：
  - `crates/core`：单元测试覆盖判分、SM-2 调度、统计聚合（内存 SurrealKV 实例）。
  - importer：用 xingcezhenti 抽样文件做 golden test（解析结果与预期 JSON 比对）。
  - 前端：组件级测试只覆盖刷题交互主流程（判分反馈、错题入本）。

## 8. 里程碑

| 里程碑 | 内容 | 验收标准 |
|---|---|---|
| M0 脚手架 | Tauri+Svelte 工程、嵌入式 SurrealDB 连通、CI 构建 | 空壳应用启动，写入并读回一条记录 |
| M1 题库 | importer 完成，六大模块题目入库 | 抽样 100 题字段完整率 100%，解析失败率 < 1% |
| M2 刷题 MVP | 模块练习、即时判分、错题自动入本、基础统计 | 完整刷 20 题流程无阻断性 bug |
| M3 复习闭环 | SM-2 调度、错题复习模式、收藏笔记 | 答错题按 1 天到期出现在复习队列 |
| M4 套卷+同步 | 套卷计时模式、VPS 同步、keychain 凭据 | 断网可用；联网后两端数据一致 |

## 9. 已确认假设

1. 单人使用场景；题库数据不随应用发布。
2. 前端 Svelte 5（性能/占用优先的推荐项）。
3. 第一版题库范围 = 行测/职测六大模块；公基后续单独评估来源。
4. 单用户；同步用"后写胜出"，不做 CRDT。
5. 桌面平台优先（macOS 先行，Windows/Linux 由 Tauri 顺带支持）。
