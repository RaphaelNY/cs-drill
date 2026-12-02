# M0+M1 实施计划：脚手架 + 题库导入管线

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 搭建 Tauri 2 + Svelte 5 + SurrealDB 嵌入式工程骨架，并完成 xingcezhenti 题库（515 卷 / 58,890 题）的解析、归一化去重、加权入库与导入报告。

**Architecture:** 前端 Svelte 5 仅做展示；Rust workspace 承载全部逻辑（`crates/core` 领域与数据层、`crates/importer` 导入 CLI、`src-tauri` IPC 壳）。本地 SurrealDB（SurrealKV）是唯一主库。题库只读，与用户数据分表。

**Tech Stack:** Tauri 2 / Svelte 5 + Vite + TypeScript / Rust (edition 2021) / surrealdb v4 (`kv-surrealkv` + `kv-mem`) / sha2 / unicode-normalization / regex / clap

**Spec:** `docs/plan/2026-11-26-kaobian-shuati-design.md`

**范围说明：** 本计划只覆盖设计文档的 M0（脚手架）与 M1（题库导入）。M2 刷题 MVP、M3 复习闭环、M4 套卷+同步各自有后续计划。本计划交付的可用成果：能启动的空壳应用（数据库连通）+ 完整导入本地题库。

## Global Constraints

- SurrealDB crate：`surrealdb = { version = "4", features = ["kv-surrealkv", "kv-mem"] }`；不使用已被 v4 移除的 `kv-rocksdb`。
- Rust 结构体与 DB 交互必须 derive `surrealdb::types::SurrealValue`（仅 serde derive 无法通过编译）。
- 前端 TypeScript 禁止 `any`；用 `unknown` + 类型守卫。
- 题库源文件放 `data/xingcezhenti/`（git 忽略，不分发）；图片复制到 app data 目录，DB 中存相对路径。
- 题目原文（stem/options/explanation）保留原始 Markdown/HTML，归一化只用于 hash 计算。
- 测试统一 `cargo test`；前端 `npm run build` 必须通过。
- 单人使用场景；题库内容不进入 git 仓库。

## Review Focus

（规格未明说、但最可能咬到使用者的输入情形；每条已落到对应任务的测试里）

1. **无 `✅` 标记的题**：部分早期卷只有 `**答案**：X` 行没有选项后的 ✅——解析器必须两条路径都支持 → Task 4 测试。
2. **题干含 HTML/图片**（`<p>`、`<img src="../90-图片/...">`）：stem 保留 HTML，同时抽取图片路径并改写前缀 → Task 4 测试。
3. **多选题**：`答案：ABC` 形式，answer 须解析为多元素数组且 qtype=multiple → Task 4 测试。
4. **资料分析的"材料→小题群"结构**：材料文本不属于任何单题题干，须并入其后小题的 stem → Task 4 步骤 1 现场核对真实文件后实现，Task 6 验收含人工抽查。
5. **同一题跨卷重复但选项乱序/全半角不同**：归一化 hash 必须判定为同题并合并 sources → Task 3、Task 5 测试。

---

### Task 1: Tauri 2 + Svelte 5 工程脚手架

**Files:**
- Create: `package.json`, `vite.config.ts`, `svelte.config.js`, `index.html`, `src/main.ts`, `src/App.svelte`, `src-tauri/`（由 create-tauri-app 生成）
- Create: `.gitignore`
- Modify: 无

**Interfaces:**
- Consumes: 无
- Produces: 可运行的 Tauri 工程；`npm run build`（前端构建）、`cargo check --manifest-path src-tauri/Cargo.toml`（Rust 检查）；后续任务在此骨架上添加。

- [ ] **Step 1: 生成脚手架并合并进仓库根**

仓库根已有 `docs/` 与 `.git/`，create-tauri-app 不接受非空目录，故先建到临时目录再合并：

```bash
npm create tauri-app@latest app-scaffold -- --template svelte-ts --manager npm --identifier dev.personal.shuati --name shuati -y
rsync -a app-scaffold/ ./ && rm -rf app-scaffold
npm install
```

若 `-y` 后仍有交互提示，按提示选 svelte-ts / npm 即可，效果等价。

- [ ] **Step 2: 写 .gitignore**

```gitignore
node_modules/
dist/
target/
data/
*.log
.DS_Store
src-tauri/gen/
```

- [ ] **Step 3: 验证前端构建与 Rust 编译**

Run: `npm run build`
Expected: vite 构建成功，产出 `dist/`

Run: `cargo check --manifest-path src-tauri/Cargo.toml`
Expected: 编译通过（首次较慢）

- [ ] **Step 4: Commit**

```bash
git add -A
git commit -m "chore: Tauri 2 + Svelte 5 工程脚手架"
```

---

### Task 2: crates/core —— 嵌入式 SurrealDB 连接与迁移

**Files:**
- Create: `Cargo.toml`（workspace 根）
- Create: `crates/core/Cargo.toml`
- Create: `crates/core/src/lib.rs`
- Create: `crates/core/src/db.rs`
- Modify: `src-tauri/Cargo.toml`（加入 workspace 与 core 依赖）

**Interfaces:**
- Consumes: Task 1 的工程骨架
- Produces（后续任务依赖的确切签名）:
  - `pub async fn connect(path: &str) -> surrealdb::Result<Surreal<surrealdb::engine::local::Db>>`
  - `pub async fn connect_mem() -> surrealdb::Result<Surreal<surrealdb::engine::local::Db>>`
  - `pub async fn migrate(db: &Surreal<impl surrealdb::Connection>) -> surrealdb::Result<()>`
  - `pub const NS: &str = "shuati"; pub const DB: &str = "main";`

- [ ] **Step 1: 建 workspace 与 core crate**

根 `Cargo.toml`：

```toml
[workspace]
resolver = "2"
members = ["crates/core", "crates/importer", "src-tauri"]

[workspace.dependencies]
surrealdb = { version = "4", features = ["kv-surrealkv", "kv-mem"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
serde = { version = "1", features = ["derive"] }
```

`crates/core/Cargo.toml`：

```toml
[package]
name = "core"
version = "0.1.0"
edition = "2021"

[dependencies]
surrealdb.workspace = true
tokio.workspace = true
serde.workspace = true
unicode-normalization = "0.1"
sha2 = "0.10"

[dev-dependencies]
tempfile = "3"
```

`crates/core/src/lib.rs`：

```rust
pub mod db;
pub mod model;
pub mod normalize;
```

（`model`/`normalize` 在 Task 3 填充，先建空文件 `pub mod` 占位可编译即可——直接创建空文件。）

- [ ] **Step 2: 写失败测试——连接内存库并迁移**

`crates/core/src/db.rs`：

```rust
use surrealdb::engine::local::{Db, Mem, SurrealKv};
use surrealdb::Surreal;

pub const NS: &str = "shuati";
pub const DB: &str = "main";

pub async fn connect(path: &str) -> surrealdb::Result<Surreal<Db>> {
    let db = Surreal::new::<SurrealKv>(path).await?;
    db.use_ns(NS).use_db(DB).await?;
    Ok(db)
}

pub async fn connect_mem() -> surrealdb::Result<Surreal<Db>> {
    let db = Surreal::new::<Mem>(()).await?;
    db.use_ns(NS).use_db(DB).await?;
    Ok(db)
}

pub async fn migrate(db: &Surreal<impl surrealdb::Connection>) -> surrealdb::Result<()> {
    db.query(MIGRATIONS).await?.check()?;
    Ok(())
}

const MIGRATIONS: &str = r#"
DEFINE TABLE IF NOT EXISTS meta SCHEMALESS;
DEFINE TABLE IF NOT EXISTS question SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS module ON question TYPE string;
DEFINE FIELD IF NOT EXISTS qtype ON question TYPE string;
DEFINE FIELD IF NOT EXISTS stem ON question TYPE string;
DEFINE FIELD IF NOT EXISTS options ON question TYPE array<object>;
DEFINE FIELD IF NOT EXISTS answer ON question TYPE array<string>;
DEFINE FIELD IF NOT EXISTS explanation ON question TYPE option<string>;
DEFINE FIELD IF NOT EXISTS sources ON question TYPE array<object>;
DEFINE FIELD IF NOT EXISTS weight ON question TYPE int;
DEFINE FIELD IF NOT EXISTS tags ON question TYPE array<string>;
DEFINE FIELD IF NOT EXISTS images ON question TYPE array<string>;
DEFINE FIELD IF NOT EXISTS hash ON question TYPE string;
DEFINE FIELD IF NOT EXISTS dup_candidates ON question TYPE array;
DEFINE FIELD IF NOT EXISTS qid ON question TYPE option<int>;
DEFINE INDEX IF NOT EXISTS idx_question_hash ON question FIELDS hash UNIQUE;
DEFINE INDEX IF NOT EXISTS idx_question_module ON question FIELDS module;
DEFINE INDEX IF NOT EXISTS idx_question_weight ON question FIELDS weight;
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migrate_then_write_read() {
        let db = connect_mem().await.unwrap();
        migrate(&db).await.unwrap();
        // 再跑一遍验证幂等
        migrate(&db).await.unwrap();

        #[derive(Debug, serde::Serialize, serde::Deserialize, surrealdb::types::SurrealValue)]
        struct Probe { v: int }
        // 注意：SurrealValue 对 i64 用 int；此处用 i64
        let _: Option<serde_json::Value> = db
            .query("CREATE meta:probe CONTENT { v: 1 }")
            .await
            .unwrap()
            .take(0)
            .unwrap();
        let got: Option<serde_json::Value> = db.select(("meta", "probe")).await.unwrap();
        assert!(got.is_some());
    }
}
```

说明：迁移脚本与设计文档第 4 节的差异——`question` 增加 `qid` 字段（源数据的原始题库 id，便于回溯与排查），`dup_candidates` 用宽松 `array`（元素为 record link，SCHEMAFULL 下对嵌套 record 数组的类型声明在实现时按编译器提示微调）。`attempt`/`review_item`/`note`/`exam_paper` 表在 M2/M3 的迁移里再加，本任务只建题库需要的部分。

- [ ] **Step 3: 跑测试确认失败**

Run: `cargo test -p core`
Expected: 编译失败（`model`/`normalize` 模块为空但已 `pub mod`，且 `migrate` 未实现时测试不存在——先建空的 `model.rs`、`normalize.rs` 使编译通过，测试因断言/实现缺失而失败）

- [ ] **Step 4: 实现 migrate（即 Step 2 中的代码），跑通测试**

Run: `cargo test -p core`
Expected: `migrate_then_write_read` PASS

- [ ] **Step 5: src-tauri 接入 workspace 并验证连通**

`src-tauri/Cargo.toml` 的 `[dependencies]` 加 `core = { path = "../crates/core" }`，并在 `[workspace]` 继承（若 create-tauri-app 生成的 src-tauri 自带 workspace 声明则移除，由根 workspace 统一管理）。在 `src-tauri/src/lib.rs` 的 setup 中调用 `core::db::connect` 到 app data 目录并 `migrate`，失败时 `panic!` 带路径信息（M0 验收：应用启动即建库）。

Run: `cargo check --manifest-path src-tauri/Cargo.toml && cargo test -p core`
Expected: 全部通过

- [ ] **Step 6: Commit**

```bash
git add -A
git commit -m "feat(core): 嵌入式 SurrealDB 连接与题库 schema 迁移"
```

---

### Task 3: core::model 与 core::normalize —— 题目模型与归一化哈希

**Files:**
- Create/Fill: `crates/core/src/model.rs`
- Create/Fill: `crates/core/src/normalize.rs`

**Interfaces:**
- Consumes: Task 2 的 db 模块
- Produces:
  - `pub struct Question { pub id: Option<RecordId>, pub module: String, pub qtype: String, pub stem: String, pub options: Vec<QuestionOption>, pub answer: Vec<String>, pub explanation: Option<String>, pub sources: Vec<Source>, pub weight: i64, pub tags: Vec<String>, pub images: Vec<String>, pub hash: String, pub dup_candidates: Vec<RecordId>, pub qid: Option<i64> }`
  - `pub struct QuestionOption { pub key: String, pub text: String }`
  - `pub struct Source { pub year: i64, pub region: String, pub paper: String, pub seq: i64 }`
  - `pub fn content_hash(stem: &str, options: &[QuestionOption], answer: &[String]) -> String`
  - `pub fn normalize_text(s: &str) -> String`

- [ ] **Step 1: 写失败测试（normalize.rs 内 `#[cfg(test)]`）**

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::QuestionOption;

    fn opt(key: &str, text: &str) -> QuestionOption {
        QuestionOption { key: key.into(), text: text.into() }
    }

    #[test]
    fn full_half_width_equal() {
        // 全角ＡＢＣ／半角ABC、全角空格 → 同一 hash
        let a = content_hash("下列说法正确的是（　）", &[opt("A", "１２３")], &["A".into()]);
        let b = content_hash("下列说法正确的是( )", &[opt("A", "123")], &["A".into()]);
        assert_eq!(a, b);
    }

    #[test]
    fn option_order_irrelevant() {
        let opts1 = vec![opt("A", "甲"), opt("B", "乙")];
        let opts2 = vec![opt("A", "乙"), opt("B", "甲")];
        // 选项乱序但答案文本相同 → 同一 hash（答案按文本参与）
        let a = content_hash("题干", &opts1, &["甲".into()]);
        let b = content_hash("题干", &opts2, &["甲".into()]);
        assert_eq!(a, b);
    }

    #[test]
    fn different_answer_text_differs() {
        let opts = vec![opt("A", "甲"), opt("B", "乙")];
        let a = content_hash("题干", &opts, &["甲".into()]);
        let b = content_hash("题干", &opts, &["乙".into()]);
        assert_ne!(a, b);
    }

    #[test]
    fn whitespace_and_blank_placeholder() {
        let a = content_hash("题目  内容\n____  结束", &[opt("A", "x")], &["A".into()]);
        let b = content_hash("题目 内容 （ ） 结束", &[opt("A", "x")], &["A".into()]);
        assert_eq!(a, b);
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p core normalize`
Expected: 编译失败（函数未定义）

- [ ] **Step 3: 实现 model 与 normalize**

`crates/core/src/model.rs`：

```rust
use serde::{Deserialize, Serialize};
use surrealdb::types::{RecordId, SurrealValue};

#[derive(Debug, Clone, Serialize, Deserialize, SurrealValue)]
pub struct QuestionOption {
    pub key: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, SurrealValue)]
pub struct Source {
    pub year: i64,
    pub region: String,
    pub paper: String,
    pub seq: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, SurrealValue)]
pub struct Question {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<RecordId>,
    pub module: String,
    pub qtype: String,
    pub stem: String,
    pub options: Vec<QuestionOption>,
    pub answer: Vec<String>,
    pub explanation: Option<String>,
    pub sources: Vec<Source>,
    pub weight: i64,
    pub tags: Vec<String>,
    pub images: Vec<String>,
    pub hash: String,
    #[serde(default)]
    pub dup_candidates: Vec<RecordId>,
    pub qid: Option<i64>,
}
```

`crates/core/src/normalize.rs`：

```rust
use crate::model::QuestionOption;
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

/// 归一化：NFKC（全角→半角、兼容字符折叠）→ 去填空占位符 → 折叠空白 → 去首尾空白
pub fn normalize_text(s: &str) -> String {
    let nfkc: String = s.nfkc().collect();
    let no_blank = strip_blank_placeholders(&nfkc);
    let collapsed = no_blank.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.trim().to_string()
}

fn strip_blank_placeholders(s: &str) -> String {
    // "（ ）" "( )" "（　）" "____" "……" 等占位差异归一为空
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '（' || chars[i] == '(' {
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_whitespace() || chars[j] == '_') {
                j += 1;
            }
            if j < chars.len() && (chars[j] == '）' || chars[j] == ')') {
                i = j + 1; // 整个占位符丢弃
                continue;
            }
        }
        if chars[i] == '_' {
            i += 1;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// hash 输入 = 归一化题干 + 排序后的归一化选项文本 + 排序后的归一化答案文本
pub fn content_hash(stem: &str, options: &[QuestionOption], answer: &[String]) -> String {
    let mut opt_texts: Vec<String> = options.iter().map(|o| normalize_text(&o.text)).collect();
    opt_texts.sort();
    let mut ans_texts: Vec<String> = answer
        .iter()
        .filter_map(|key| options.iter().find(|o| &o.key == key))
        .map(|o| normalize_text(&o.text))
        .collect();
    ans_texts.sort();
    let payload = format!(
        "{}\u{1f}{}\u{1f}{}",
        normalize_text(stem),
        opt_texts.join("\u{1e}"),
        ans_texts.join("\u{1e}")
    );
    format!("{:x}", Sha256::digest(payload.as_bytes()))
}
```

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p core`
Expected: 4 个 normalize 测试 + Task 2 测试全部 PASS

- [ ] **Step 5: Commit**

```bash
git add -A
git commit -m "feat(core): 题目数据模型与归一化内容哈希"
```

---

### Task 4: importer::parser —— xingcezhenti Markdown 解析

**Files:**
- Create: `crates/importer/Cargo.toml`
- Create: `crates/importer/src/lib.rs`
- Create: `crates/importer/src/parser.rs`
- Create: `crates/importer/tests/fixtures/sample-paper.md`
- Create: `crates/importer/tests/parser_golden.rs`

**Interfaces:**
- Consumes: `core::model::{QuestionOption, Source}`、`core::normalize`
- Produces:
  - `pub struct ParsedQuestion { pub seq: i64, pub qid: Option<i64>, pub tag: Option<String>, pub stem: String, pub options: Vec<QuestionOption>, pub answer: Vec<String>, pub explanation: Option<String>, pub images: Vec<String> }`
  - `pub struct ParsedPaper { pub title: String, pub year: i64, pub region: String, pub module: String, pub questions: Vec<ParsedQuestion> }`
  - `pub fn parse_paper(markdown: &str) -> Result<ParsedPaper, ParseError>`
  - `ParseError` 带行号信息（`thiserror`）

真实格式依据（取自 `02-常识判断/2016年国家公务员录用考试《行测》题（地市级）.md`）：

- YAML frontmatter：`类型/试卷/地区/年份/模块/题数/来源`，值带双引号。
- 题块标题：`## 第 1 题　<sub>qid 1746630 · 人文常识</sub>`（注意全角空格，`<sub>` 内为 qid 与考点标签）。
- 题干：标题后到首个选项行之间，可能是 Markdown 或含 `<p>/<img>` 的 HTML。
- 选项行：`- **A**. 选项文本`，正确选项行尾带全角空格 + `✅`。
- `**答案**：D` 一行；`**官方解析**` 之后到 `---` 之间为解析正文。
- 资料分析卷存在"材料 → 小题群"：材料文本出现在小题之前，不属于任何一题的题干。

- [ ] **Step 1: 核对资料分析真实文件格式**

用 FetchURL 或本地（若已 clone）读一篇 `06-资料分析/` 下的卷子，确认材料块的 Markdown 形态（标题层级/分隔方式）。把观察结果写进本任务 commit message。解析规则据此定为：**不属于任何题块的游离文本（frontmatter 与卷首引用行除外），并入其后第一题的 stem 前缀**，格式为 `材料原文\n\n---\n\n原题干`。若实际格式与本规则冲突，以实现时核对结果为准并更新本计划。

- [ ] **Step 2: 写 fixture 与失败测试**

`crates/importer/tests/fixtures/sample-paper.md`：

````markdown
---
类型: "真题"
试卷: "2020年测试卷《行测》题（网友回忆版）"
地区: "测试"
年份: "2020"
模块: "常识判断"
题数: "3"
来源: "tiku.db 原始题库（未蒸馏）"
---

# 2020年测试卷《行测》题（网友回忆版）

> 常识判断 · 3 题 · 测试 2020

## 第 1 题　<sub>qid 1001 · 法律常识</sub>

下列说法正确的是：

- **A**. 选项甲　✅
- **B**. 选项乙
- **C**. 选项丙
- **D**. 选项丁

**答案**：A

**官方解析**

这是第一题的解析。

---

## 第 2 题　<sub>qid 1002 · 科技常识</sub>

<p>图中 <img width="700px" src="../90-图片/题目图/abc.jpg" /> 表示什么？</p>

- **A**. 选项甲
- **B**. 选项乙

**答案**：AB

**官方解析**

多选解析。

---

## 第 3 题　<sub>qid 1003 · 人文常识</sub>

无勾选题，只有答案行。

- **A**. 选项甲
- **B**. 选项乙　✅

**答案**：B

**官方解析**

第三题解析。
````

`crates/importer/tests/parser_golden.rs`：

```rust
use importer::parser::parse_paper;

#[test]
fn parses_sample_paper() {
    let md = include_str!("fixtures/sample-paper.md");
    let paper = parse_paper(md).expect("parse ok");

    assert_eq!(paper.title, "2020年测试卷《行测》题（网友回忆版）");
    assert_eq!(paper.year, 2020);
    assert_eq!(paper.region, "测试");
    assert_eq!(paper.module, "常识判断");
    assert_eq!(paper.questions.len(), 3);

    let q1 = &paper.questions[0];
    assert_eq!(q1.qid, Some(1001));
    assert_eq!(q1.tag.as_deref(), Some("法律常识"));
    assert_eq!(q1.stem.trim(), "下列说法正确的是：");
    assert_eq!(q1.options.len(), 4);
    assert_eq!(q1.answer, vec!["A"]);
    assert_eq!(q1.explanation.as_deref(), Some("这是第一题的解析。"));

    // HTML 题干：保留原文，图片路径改写到 images/ 前缀
    let q2 = &paper.questions[1];
    assert!(q2.stem.contains("<img"));
    assert_eq!(q2.images, vec!["images/题目图/abc.jpg".to_string()]);
    assert_eq!(q2.answer, vec!["A", "B"]); // 多选

    // 无 ✅ 只有答案行的题也能解析
    let q3 = &paper.questions[2];
    assert_eq!(q3.answer, vec!["B"]);
}
```

- [ ] **Step 3: 跑测试确认失败**

Run: `cargo test -p importer`
Expected: 编译失败（`parse_paper` 未定义）。先建 `crates/importer/Cargo.toml`：

```toml
[package]
name = "importer"
version = "0.1.0"
edition = "2021"

[dependencies]
core = { path = "../core" }
regex = "1"
thiserror = "2"
walkdir = "2"
clap = { version = "4", features = ["derive"] }
serde_json = "1"
anyhow = "1"
tokio.workspace = true
surrealdb.workspace = true

[[bin]]
name = "importer"
path = "src/main.rs"
```

`src/lib.rs`：`pub mod parser;`；`src/main.rs` 先留空 `fn main() {}`。

- [ ] **Step 4: 实现 parser**

要点（完整实现按此写，正则基于 Step 1 核对的真实格式）：

```rust
use core::model::QuestionOption;
use regex::Regex;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ParseError {
    #[error("frontmatter 缺失或字段不全: {0}")]
    Frontmatter(String),
    #[error("第 {0} 题解析失败: {1}")]
    Question(i64, String),
}

// parse_paper 流程：
// 1. 剥离 frontmatter（首个 --- 与第二个 --- 之间），逐行 `key: "value"` 解析
//    提取 试卷/地区/年份/模块；缺任一 → ParseError::Frontmatter
// 2. 正文按 `(?m)^## 第 (\d+) 题` 切分；每块：
//    - 标题行提取 qid 与 tag：`<sub>qid (\d+) · (.+?)</sub>`
//    - 选项行：`(?m)^- \*\*([A-Z])\*\*\. (.+?)(　✅)?$`；行尾 ✅ 记入 checked 集合
//    - `**答案**：([A-Z]+)` → answer = 逐字符大写；与 checked 不一致时以答案行为准
//    - `**官方解析**` 之后、块尾 `---` 之前 → explanation（trim）
//    - 题干 = 标题行之后、首个选项行之前的文本（trim）；其中
//      `<img ... src="../90-图片/([^"]+)"` 改写为 `images/$1` 并收集进 images
//    - qtype：answer.len() > 1 → "multiple"，否则 "single"
// 3. 游离文本（卷首 `>` 引用行除外）并入其后第一题 stem 前缀（资料分析材料）
```

- [ ] **Step 5: 跑测试确认通过**

Run: `cargo test -p importer`
Expected: `parses_sample_paper` PASS

- [ ] **Step 6: Commit**

```bash
git add -A
git commit -m "feat(importer): xingcezhenti Markdown 解析器（含资料分析材料并入规则）"
```

---

### Task 5: importer::store —— 去重合并与疑似重复检测入库

**Files:**
- Create: `crates/importer/src/store.rs`
- Create: `crates/importer/src/similar.rs`
- Modify: `crates/importer/src/lib.rs`（`pub mod store; pub mod similar;`）

**Interfaces:**
- Consumes: Task 2 `db::{connect_mem, migrate}`；Task 3 `model::{Question, Source}`、`normalize::content_hash`；Task 4 `ParsedPaper/ParsedQuestion`
- Produces:
  - `pub async fn import_paper(db: &Surreal<Db>, paper: &ParsedPaper) -> anyhow::Result<ImportStats>`
  - `pub struct ImportStats { pub created: usize, pub merged: usize, pub dup_flagged: usize }`
  - `pub fn jaccard_ngram(a: &str, b: &str, n: usize) -> f64`

- [ ] **Step 1: 写失败测试**

`store.rs` 内 `#[cfg(test)]`：

```rust
#[tokio::test]
async fn same_question_two_papers_merges_sources_and_weight() {
    let db = core::db::connect_mem().await.unwrap();
    core::db::migrate(&db).await.unwrap();

    let q = parsed_q("下列说法正确的是", vec![("A", "甲"), ("B", "乙")], vec!["A"]);
    let p1 = paper("2020年A省卷", 2020, "A省", vec![q.clone()]);
    let p2 = paper("2021年B省卷", 2021, "B省", vec![q]);

    let s1 = import_paper(&db, &p1).await.unwrap();
    let s2 = import_paper(&db, &p2).await.unwrap();
    assert_eq!((s1.created, s1.merged), (1, 0));
    assert_eq!((s2.created, s2.merged), (1, 1)); // created 统计新建；merged 统计合并

    let all: Vec<Question> = db.select("question").await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].sources.len(), 2);
    assert_eq!(all[0].weight, 2);
}

#[tokio::test]
async fn near_duplicate_flagged_not_merged() {
    let db = core::db::connect_mem().await.unwrap();
    core::db::migrate(&db).await.unwrap();

    let q1 = parsed_q("下列关于宪法的说法正确的是", vec![("A", "甲"), ("B", "乙")], vec!["A"]);
    let q2 = parsed_q("下列关于宪法的说法错误的是", vec![("A", "丙"), ("B", "丁")], vec!["B"]);
    import_paper(&db, &paper("卷一", 2020, "A", vec![q1])).await.unwrap();
    let stats = import_paper(&db, &paper("卷二", 2021, "B", vec![q2])).await.unwrap();

    assert_eq!(stats.created, 1); // 措辞不同 → 新题
    assert_eq!(stats.dup_flagged, 1); // 但互相标记疑似重复
    let all: Vec<Question> = db.select("question").await.unwrap();
    assert_eq!(all.len(), 2);
    assert!(!all[0].dup_candidates.is_empty() || !all[1].dup_candidates.is_empty());
}

#[test]
fn jaccard_basic() {
    assert!(jaccard_ngram("下列关于宪法的说法", "下列关于宪法的表述", 3) > 0.5);
    assert_eq!(jaccard_ngram("aaaa", "aaaa", 3), 1.0);
    assert_eq!(jaccard_ngram("甲乙丙", "丁戊己", 3), 0.0);
}
```

（`parsed_q`/`paper` 是测试辅助构造函数，实现时写在测试模块里。）

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p importer store`
Expected: 编译失败（`import_paper` 未定义）

- [ ] **Step 3: 实现 similar 与 store**

`similar.rs`：

```rust
use std::collections::HashSet;

pub fn jaccard_ngram(a: &str, b: &str, n: usize) -> f64 {
    let grams = |s: &str| -> HashSet<String> {
        let chars: Vec<char> = s.chars().collect();
        if chars.len() < n { return [s.to_string()].into_iter().collect(); }
        (0..=chars.len() - n).map(|i| chars[i..i + n].iter().collect()).collect()
    };
    let (ga, gb) = (grams(a), grams(b));
    let inter = ga.intersection(&gb).count() as f64;
    let union = ga.union(&gb).count() as f64;
    if union == 0.0 { 0.0 } else { inter / union }
}
```

`store.rs` 的 `import_paper` 流程：

1. 对每题：`hash = content_hash(stem, options, answer)`。
2. `SELECT * FROM question WHERE hash = $hash`：命中 → 若 `sources` 中无同 `(paper, seq)` 出处则 push，`weight = sources.len()`，`db.update(id).content(q)`；计 merged。
3. 未命中 → 疑似重复检测：对同 module 已有题目（首次 import 时一次性读入内存缓存 `(RecordId, normalize_text(stem))`，随导入增量追加）算 `jaccard_ngram(归一化题干, ..., 3)`，≥ 0.85 的双方互写 `dup_candidates`；计 dup_flagged。然后新建 Question（`weight = 1`），计 created。
4. `qtype`：answer.len() > 1 → "multiple" else "single"；`tags` = 题块 `<sub>` 标签（如"法律常识"）。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p importer`
Expected: store 3 个测试 + parser 测试全部 PASS

- [ ] **Step 5: Commit**

```bash
git add -A
git commit -m "feat(importer): 归一化哈希去重合并、权重维护与疑似重复标记"
```

---

### Task 6: importer CLI —— 全量导入与报告

**Files:**
- Create/Fill: `crates/importer/src/main.rs`
- Create: `crates/importer/src/report.rs`

**Interfaces:**
- Consumes: Task 4 `parse_paper`；Task 5 `import_paper`；Task 2 `db::{connect, migrate}`
- Produces: CLI `importer --data <题库目录> --db <数据库路径> [--report <报告路径>]`；报告文件 `import-report.md`

- [ ] **Step 1: 实现 CLI 主流程**

```rust
// main.rs 流程：
// 1. clap 解析 --data / --db / --report（默认 import-report.md）
// 2. db::connect(&db_path) + migrate
// 3. walkdir 遍历 data 目录下所有 .md（跳过 README.md、蒸馏方法参考.md）
//    目录名（01-政治理论 等）作为 module 兜底；frontmatter 模块字段优先
// 4. 每篇 parse_paper：
//    - Ok → import_paper，累计 ImportStats
//    - Err → 记录 (文件路径, 错误) 进报告，继续下一篇（不静默、不中断）
// 5. 图片：将 data/<题库>/90-图片 整体复制到 <db 同级>/images/
// 6. 写报告：总卷数/总题数/created/merged/dup_flagged/解析失败清单/疑似重复对清单
//    控制台打印同样摘要
```

- [ ] **Step 2: 准备真实题库并全量导入（M1 验收）**

```bash
git clone --depth 1 https://github.com/ERRRC/xingcezhenti data/xingcezhenti
cargo run -p importer --release -- --data data/xingcezhenti --db data/shuati.db
```

- [ ] **Step 3: 验收核对**

- 报告总题数 ≈ 58,890（解析失败数 < 1%，失败清单可逐条人工看）；
- 抽样 100 题字段完整（脚本或手动抽查：stem/options/answer/explanation 非空率 100%）；
- 用 `surreal sql` 或临时代码抽查：存在 `weight > 1` 的题（跨卷重复确实被合并）、疑似重复报告非空；
- 人工抽查 3 篇资料分析卷：材料文本已并入小题 stem。

- [ ] **Step 4: Commit**

```bash
git add -A
git commit -m "feat(importer): 全量导入 CLI 与导入报告（M1 完成）"
```

---

## Self-Review 记录

- **规格覆盖**：本计划覆盖设计文档 M0/M1 与 5.4 全部（归一化、去重、疑似重复、报告、图片处理）；M2+ 功能（attempt/review_item/note 表、SM-2、同步）明确留给后续计划，非遗漏。
- **类型一致性**：`Question`/`Source`/`QuestionOption` 字段名在 Task 3 定义，Task 4/5 沿用；`import_paper` 签名与 Task 5 测试、Task 6 调用一致；`connect`/`connect_mem`/`migrate` 签名在 Task 2 定义、Task 5/6 消费。
- **已知风险**：surrealdb v4 的 `DEFINE FIELD ... TYPE array<object>` 与 derive `SurrealValue` 对嵌套 struct 数组的具体要求可能在编译期需要微调（如 `options` 的 object 形状声明）——实现时以编译器与官方 Embedding 文档为准，不改变对外签名。
