# AGENTS.md

## 代码组织与拆分约定

**模块文件风格**：一律用 Rust 2018 的 `foo.rs` + `foo/` 目录，**不写 `foo/mod.rs`**。
子模块放 `src/foo/bar.rs`，父文件 `src/foo.rs` 里 `pub mod bar;` 即可，`lib.rs` 的 `pub mod foo;` 不用动。

**什么时候拆**：单文件超过约 600–800 行就该评估；超过 1200 行必须拆。

**怎么拆（语义保持）**：
1. 先按「取数 / 聚合 / 渲染」三段切，每段能独立单测。
2. TUI 外壳单独一个文件（如 `review/tui_api.rs`），行内流程原样保留。
3. 只做移动与可见性调整（`pub(crate)` / `pub(super)`），**不改逻辑、不改公开签名**。
4. 一次拆 2–3 个文件后编译验证一次；纯移动（不改逻辑）允许攒批，等统一 build 时一起确认。
5. `main.rs` 最后动（入口），先建 `cli/` 再搬。

**既定拆分顺序**（按收益）：

| 文件 | 目标 |
|---|---|
| `stats.rs` | `stats.rs` + `stats/{fetch.rs, aggregate.rs, render.rs, home.rs}` |
| `review.rs` | `review.rs` + `review/{sm2.rs, queue.rs, tui_api.rs}` |
| `paper.rs` | `paper.rs` + `paper/{generate.rs, session.rs, report.rs, list.rs}` |
| `dup.rs` | `dup.rs` + `dup/{detect.rs, report.rs}` |
| `random.rs` | `random.rs` + `random/{queue.rs, session.rs}` |
| `sync.rs` | `sync.rs` + `sync/{report.rs, devices.rs}` |
| `db.rs` | `db.rs` + `db/{schema.rs, session.rs, question.rs}` |
| `main.rs` | `main.rs` + `cli/{args.rs, repl.rs, boot.rs}` |
| `ui.rs` | `ui.rs` + `ui/{color.rs, layout.rs, question.rs}` |

**验证**：拆完至少 `cargo check -p shuati-cli` 通过；发布前跑全量测试与 clippy。
