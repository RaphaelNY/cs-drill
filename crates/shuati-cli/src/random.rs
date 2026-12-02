//! 全随机无限刷题：`random [-i|--images] [本轮题量]`，抽到哪算哪，随时 `q` 结束。
//!
//! # 为什么没有题量快照
//! 练习 / 套卷都得先把题目写进 `practice_session.questions` 才能开跑；无限模式没有上限，
//! 快照写多少都不对。所以这里反过来做：开局只洗一份**候选 id 队列**（线上 17,773 /
//! 28,665 个 id，一次查询拿完，约 1.4 s），每题再按 id 取整题（1 ms 级）。于是
//! `question_count` 老实写 0、`questions` 空数组，`cursor` 记「本轮出到第几题」。
//! 题目中途被删时按 id 取不到，跳过继续——队列本身不受影响（这也是不复用 SQL 游标的理由：
//! 4.0.1 没有 `ORDER BY rand()`，`array::remove` 又是按下标删，服务端做不了「随取随洗」）。
//!
//! # 抽到哪算哪
//! [`DrawQueue`] 一轮洗牌用完才重洗：一轮之内绝不重复，走完一轮才可能撞见同一题。
//! `count_hint`（`random 50`）只是本轮收尾提示，不是题量，见 [`RandomArgs::count_hint`]。
//!
//! # 含图题
//! 终端渲染不了图，默认用 `array::len(images) = 0` 排除（线上 10,892 题含图，占 38%）；
//! `-i` 才纳入。候选池按真实 `count()` 报数，不写死。
//!
//! # 中断
//! `q` 与 **EOF** 等价（Ctrl-C 会让 stdin 立刻返回 EOF）：两条路都写
//! `status='finished'` 再打总结，不留 `active` 的僵尸会话。

use crate::db::{self, Db};
use crate::domain::{self, AnswerInput};
use crate::{note, review, ui};
use anyhow::{Context, Result};
use shuati_core::model::Question;
use std::io::{BufRead, Write};
use std::time::Instant;
use crate::db::QuestionFilter;
use surrealdb::engine::any::Any;
use surrealdb::types::{RecordId, SurrealValue};
use surrealdb::Surreal;

const USAGE: &str = "用法：random [-i|--images] [--wrong|--new] [本轮题量]\
     （-i 纳入含图题；--wrong 只抽错题；--new 只抽没做过的；数字只是本轮收尾提示）";

// ============================================================
// 参数与纯逻辑（可离线定序单测）
// ============================================================

/// `random` 的参数
#[derive(Debug, Clone, PartialEq)]
pub struct RandomArgs {
    /// `-i` / `--images`：把含图题也纳入候选池
    pub include_images: bool,
    /// 本轮提示题量：出到第 N 题就收尾。`None` = 真的无限。
    /// 以**出题数**计（跳过也推进，与显示序号一致），不是已答数。
    pub count_hint: Option<usize>,
    /// 抽题范围：全部 / 只练没做过 / 只练错题
    pub filter: QuestionFilter,
}

/// 解析参数：`[-i|--images]` + 至多一个纯数字题量，其余一律报用法。
///
/// 数字出现两次时后者为准（`random 10 20` = `random 20`），不报错也不累加。
pub fn parse_args(args: &[String]) -> Result<RandomArgs, String> {
    let mut include_images = false;
    let mut count_hint: Option<usize> = None;
    let mut filter = QuestionFilter::All;
    for a in args {
        if let Some(f) = QuestionFilter::from_flag(a) {
            if filter != QuestionFilter::All {
                return Err("过滤只能选一个：--wrong 或 --new".to_string());
            }
            filter = f;
            continue;
        }
        match a.as_str() {
            "-i" | "--images" => include_images = true,
            // 未知开关：认不出来的东西不能静默吞掉，否则 `random -x` 会变成无限模式
            other if other.starts_with('-') => return Err(USAGE.to_string()),
            other => {
                let n: usize = other.parse().map_err(|_| USAGE.to_string())?;
                if n == 0 {
                    return Err("本轮题量至少 1 题；要真无限就别写数字".to_string());
                }
                count_hint = Some(n);
            }
        }
    }
    Ok(RandomArgs {
        include_images,
        count_hint,
        filter,
    })
}

/// Fisher-Yates 洗牌（由后往前）。`rand` 返回 `[0,1)` 均匀随机数，测试注入定序序列。
///
/// 不修改入参，返回新 `Vec`；长度与元素集合不变（只是顺序变）。
pub fn shuffled<T: Clone>(items: &[T], rand: impl FnMut() -> f64) -> Vec<T> {
    let mut rand = rand;
    shuffle_indices(items.len(), &mut rand)
        .into_iter()
        .map(|i| items[i].clone())
        .collect()
}

/// 洗牌一个下标排列：`order[k]` = 本轮第 k 个取的源下标。
///
/// 收 `&mut dyn FnMut` 而不是泛型：这里只洗一遍下标，动态派发足够，
/// 也免得每种随机源各单态化一份。
fn shuffle_indices(n: usize, rand: &mut dyn FnMut() -> f64) -> Vec<usize> {
    let mut order: Vec<usize> = (0..n).collect();
    for i in (1..n).rev() {
        let j = pick_index(rand(), i + 1);
        order.swap(i, j);
    }
    order
}

/// `rand() * span` → `[0, span)` 的下标。
///
/// 注入的随机源可能返回 1.0、负数或 NaN（测试里为了定序都会出现），
/// 所以这里自己钳：非有限/负数按 0，1.0 按 `span - 1`，绝不越界。
fn pick_index(r: f64, span: usize) -> usize {
    if span <= 1 {
        return 0;
    }
    let scaled = r * span as f64;
    if !scaled.is_finite() || scaled <= 0.0 {
        return 0;
    }
    (scaled as usize).min(span - 1)
}

/// 无限抽题队列：洗好一轮，逐个取；一轮取尽后重洗再来。
///
/// 源数据保持调用方给的顺序（只当抽样源），`order` 才是当前这一轮的发牌顺序，
/// 所以「重洗」不会打乱源数据，题量变化也不影响已经发出的部分。
///
/// 随机源以泛型参数 `F` 存着（不是 `Box<dyn FnMut>`）：测试注入的定序源常借用外部状态，
/// 装箱会被 `'static` 挡住；泛型版零分配，`new` 也就照契约收 `impl FnMut() -> f64`。
pub struct DrawQueue<T, F: FnMut() -> f64> {
    source: Vec<T>,
    order: Vec<usize>,
    /// 本轮已经取到 `order` 的第几个
    pos: usize,
    /// 累计发出多少题（= 本轮出题序号）
    served: usize,
    rand: F,
}

impl<T: Clone, F: FnMut() -> f64> DrawQueue<T, F> {
    pub fn new(items: Vec<T>, rand: F) -> Self {
        let mut rand = rand;
        let order = shuffle_indices(items.len(), &mut rand);
        DrawQueue {
            source: items,
            order,
            pos: 0,
            served: 0,
            rand,
        }
    }

    /// 下一题；池子为空时 `None`。一轮取尽会自动重洗，池子非空就永远有下一题。
    ///
    /// 名字不叫 `next` 会更好？它确实不是 `Iterator`（取尽后重洗，永不终止），
    /// 保持 `next` 是为了流程代码读起来直白；这里显式豁免 clippy 的命名提示。
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<T> {
        if self.source.is_empty() {
            return None;
        }
        if self.pos >= self.order.len() {
            let n = self.source.len();
            let order = shuffle_indices(n, &mut self.rand);
            self.order = order;
            self.pos = 0;
        }
        let idx = *self.order.get(self.pos)?;
        self.pos += 1;
        self.served += 1;
        Some(self.source[idx].clone())
    }

    /// 累计发出题数（含跳过；即当前题的 1 起序号）
    pub fn served(&self) -> usize {
        self.served
    }
}

// ============================================================
// 展示件
// ============================================================

/// 千分位（`17,773`）。`paper.rs` 里那份是私有实现，跨写域引用不划算，这里自带 8 行。
fn thousands(n: i64) -> String {
    let digits = n.abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    if n < 0 {
        format!("-{out}")
    } else {
        out
    }
}

/// 秒数 → `03:21`（不足 1 小时，分钟补零）或 `1:02:03`。负数按 0。
///
/// 分钟补零和 `paper::fmt_clock`（`3:21`）不同：无限模式的题头要写「已用 03:21」，
/// 定宽读起来不跳；总结行同一个函数，整轮口径一致。
fn fmt_clock(secs: i64) -> String {
    let total = secs.max(0);
    let (hours, minutes, seconds) = (total / 3600, (total % 3600) / 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

/// 开局一行：候选池真实题量 + 含图题口径 + 退出方式。
fn header_line(total: i64, include_images: bool, filter: QuestionFilter) -> String {
    let pool = if include_images {
        "含含图题"
    } else {
        "含图题已跳过"
    };
    let scope = match filter {
        QuestionFilter::All => "",
        QuestionFilter::New => " · 只抽没做过的",
        QuestionFilter::Wrong => " · 只抽错题",
    };
    format!(
        "全随机模式 · 可选 {} 题（{pool}{scope}）· 随时 q 结束",
        thousands(total)
    )
}

/// 每题平均耗时（秒）：按**逐题作答耗时之和**算，不含跳过与挂机时间。
fn avg_seconds(answer_ms: i64, answered: i64) -> f64 {
    if answered > 0 {
        answer_ms.max(0) as f64 / answered as f64 / 1000.0
    } else {
        0.0
    }
}

/// 收尾总结：`随机结束：答 N 题 / 对 M / 正确率 X% / 用时 mm:ss / 平均每题 S 秒`。
fn summary_line(answered: i64, correct: i64, elapsed_ms: i64, answer_ms: i64) -> String {
    format!(
        "随机结束：答 {answered} 题 / 对 {correct} / 正确率 {:.1}% / 用时 {} / 平均每题 {:.1} 秒",
        ui::pct(correct, answered),
        fmt_clock(elapsed_ms.max(0) / 1000),
        avg_seconds(answer_ms, answered),
    )
}

/// 题面：无限模式没有总数，`ui::show_question` 会打成 `[12/0]`（看着像 bug）。
///
/// 所以复用它渲染题干 / 选项，只把首行换成 `[第 12 题] 模块 · 单选 · 已用 03:21`：
/// 既不复制 `html_to_text` 的渲染逻辑，也不用改 `ui.rs`（那是别人的写域）。
fn show_question_infinite<W: Write>(
    out: &mut W,
    shown: usize,
    elapsed_secs: i64,
    q: &Question,
) -> std::io::Result<()> {
    // 无限模式没有总数：`total = 0` 时 ui 只打「第 N 题」，不会出现 `/0`
    ui::show_question(
        out,
        shown,
        0,
        q,
        &format!("已用 {}", fmt_clock(elapsed_secs)),
    )
}

// ============================================================
// 数据库薄层：统一接 `Surreal<Any>`，测试用内存库直接驱动同一段代码
// ============================================================

#[derive(Debug, SurrealValue)]
struct CountRow {
    total: i64,
}

/// 候选池题量（空表按 0）。
///
/// 含图口径直接用 `array::len(images) = 0` 过滤，不依赖「含图」标签是否回填过——
/// 标签是给人看的，`images` 才是事实。
async fn candidate_count(
    client: &Surreal<Any>,
    include_images: bool,
    filter: QuestionFilter,
) -> Result<i64> {
    let sql = format!(
        "SELECT count() AS total FROM question {} GROUP ALL",
        where_clause(include_images, filter)
    );
    let rows: Vec<CountRow> = client.query(sql).await?.take(0)?;
    Ok(rows.first().map(|r| r.total).unwrap_or(0))
}

/// 候选池的 WHERE 片段（含 `WHERE`；条件为空时是空串）
fn where_clause(include_images: bool, filter: QuestionFilter) -> String {
    let mut conds: Vec<&str> = Vec::new();
    if !include_images {
        conds.push("array::len(images) = 0");
    }
    match filter {
        QuestionFilter::All => {}
        QuestionFilter::New => conds.push("id NOT IN (SELECT VALUE question FROM attempt)"),
        QuestionFilter::Wrong => {
            conds.push("id IN (SELECT VALUE question FROM review_item WHERE wrong_count > 0)")
        }
    }
    if conds.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conds.join(" AND "))
    }
}

/// 候选 id 全量（开局一次拿完，本机洗牌）
async fn candidate_ids(
    client: &Surreal<Any>,
    include_images: bool,
    filter: QuestionFilter,
) -> Result<Vec<RecordId>> {
    let sql = format!(
        "SELECT VALUE id FROM question {}",
        where_clause(include_images, filter)
    );
    Ok(client.query(sql).await?.take(0)?)
}

/// 开局建会话：`mode='random'`，`question_count` 写 0（无限模式没有题量快照），
/// `questions` 空数组（没有队列快照，不参与 `resume`）。
async fn open_session(client: &Surreal<Any>, device_id: &str) -> Result<RecordId> {
    let created: Option<RecordId> = client
        .query(
            "CREATE practice_session CONTENT {
                mode: 'random', status: 'active', title: $t,
                module: NONE, paper: NONE, order_mode: 'random', weighted: false,
                question_count: 0, questions: [], cursor: 0,
                answered_count: 0, correct_count: 0, started_at: time::now(),
                elapsed_ms: 0, device_id: $d, owner: $auth.id, created_at: time::now(),
                updated_at: time::now()
            }",
        )
        .bind(("t", "随机无限".to_string()))
        .bind(("d", device_id.to_string()))
        .await?
        .take(0)?;
    created.context("创建随机会话失败：无 id 返回")
}

/// 记录一题作答：`mode='random'`、`seq` 为会话内 1 起已答序号。
#[allow(clippy::too_many_arguments)] // 一次作答的字段就是这么多，拆参数结构体反而绕
async fn write_attempt(
    client: &Surreal<Any>,
    session: &RecordId,
    question: &RecordId,
    seq: i64,
    chosen: &[String],
    correct: bool,
    elapsed_ms: i64,
    device_id: &str,
) -> Result<()> {
    client
        .query(
            "CREATE attempt CONTENT {
                question: $q, session: $s, paper: NONE, mode: 'random', seq: $seq,
                chosen: $c, correct: $ok, elapsed_ms: $ms, review_grade: NONE,
                answered_at: time::now(), device_id: $d, owner: $auth.id,
                created_at: time::now(), updated_at: time::now()
            }",
        )
        .bind(("q", question.clone()))
        .bind(("s", session.clone()))
        .bind(("seq", seq))
        .bind(("c", chosen.to_vec()))
        .bind(("ok", correct))
        .bind(("ms", elapsed_ms))
        .bind(("d", device_id.to_string()))
        .await?
        .check()?;
    Ok(())
}

/// 每题答完回填会话计数（跳过不写）
async fn save_progress(
    client: &Surreal<Any>,
    session: &RecordId,
    answered: i64,
    correct: i64,
    cursor: i64,
    elapsed_ms: i64,
) -> Result<()> {
    client
        .query(
            "UPDATE $s SET answered_count = $a, correct_count = $c, cursor = $cur, \
             elapsed_ms = $ms, updated_at = time::now()",
        )
        .bind(("s", session.clone()))
        .bind(("a", answered))
        .bind(("c", correct))
        .bind(("cur", cursor))
        .bind(("ms", elapsed_ms))
        .await?
        .check()?;
    Ok(())
}

/// 收尾：`q`、EOF、本轮提示到点三条路都走这里（`finished`，不是 `abandoned`）
async fn close_session(
    client: &Surreal<Any>,
    session: &RecordId,
    answered: i64,
    correct: i64,
    cursor: i64,
    elapsed_ms: i64,
) -> Result<()> {
    client
        .query(
            "UPDATE $s SET status = 'finished', finished_at = time::now(), \
             answered_count = $a, correct_count = $c, cursor = $cur, elapsed_ms = $ms, \
             updated_at = time::now()",
        )
        .bind(("s", session.clone()))
        .bind(("a", answered))
        .bind(("c", correct))
        .bind(("cur", cursor))
        .bind(("ms", elapsed_ms))
        .await?
        .check()?;
    Ok(())
}

// ============================================================
// 流程
// ============================================================

/// `random` 主流程：洗候选 id → 建会话 → 逐题取整题 → 写完收尾。
pub async fn flow(
    db: &Db,
    device_id: &str,
    args: &[String],
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<()> {
    let opts = match parse_args(args) {
        Ok(o) => o,
        Err(msg) => {
            writeln!(out, "{msg}")?;
            return Ok(());
        }
    };

    let total = candidate_count(db.client(), opts.include_images, opts.filter).await?;
    writeln!(out)?;
    crate::ui::rule(
        out,
        &format!("{}{}", "全随机", if opts.include_images { " · 含含图题" } else { " · 跳过含图" }),
        &format!("{} 题可选", thousands(total)),
    )?;
    writeln!(out, "{}", crate::ui::paint(crate::ui::Tone::Dim, &header_line(total, opts.include_images, opts.filter)))?;

    let ids = candidate_ids(db.client(), opts.include_images, opts.filter).await?;
    if ids.is_empty() {
        writeln!(
            out,
            "这个范围里没有可抽的题（--wrong 需要错题本非空；--new 需要还有没做过的题；含图题加 -i 才纳入）。"
        )?;
        return Ok(());
    }

    let mut queue = DrawQueue::new(ids, rand::random::<f64>);
    let session = open_session(db.client(), device_id).await?;
    let started = Instant::now();

    let mut answered: i64 = 0;
    let mut correct: i64 = 0;
    let mut answer_ms: i64 = 0;
    // 本轮提示到点时的题量（None = q / EOF 结束）
    let mut hint_hit: Option<usize> = None;

    'round: loop {
        // 本轮提示到点：以出题数计（跳过也推进，和题头的「第 N 题」对得上）
        if let Some(n) = opts.count_hint {
            if queue.served() >= n {
                hint_hit = Some(n);
                break;
            }
        }
        let Some(qid) = queue.next() else {
            break; // 候选池非空就永远有下一题（见 DrawQueue::next），这里只是收口
        };
        let Some(q) = db.question(&qid).await? else {
            // 题目被删：跳过继续，队列已前进，不影响后面
            writeln!(out, "（题目 {} 已不存在，跳过）", db::rid_key(&qid))?;
            continue;
        };

        let shown = queue.served();
        let elapsed_secs = started.elapsed().as_secs() as i64;
        show_question_infinite(out, shown, elapsed_secs, &q)?;

        // 同一题上可能要收几行：作答元命令（f 收藏 / n 笔记）和非法输入都会重问，
        // 但不推进队列、不写作答——所以重问放在内层，外层才代表「换题」。
        let start = Instant::now();
        loop {
            write!(out, "你的答案> ")?;
            out.flush()?;
            let mut line = String::new();
            if input.read_line(&mut line)? == 0 {
                // EOF ≡ q：Ctrl-C 会让 stdin 立刻 EOF，不能当异常
                break 'round;
            }
            if note::handle_answer_meta(db, device_id, &qid, &line, out).await? {
                continue;
            }
            match domain::parse_answer_input(&line) {
                AnswerInput::Choices(keys) => {
                    let per_question_ms = start.elapsed().as_millis() as i64;
                    let ok = domain::grade(&q, &keys);
                    answered += 1;
                    if ok {
                        correct += 1;
                    }
                    answer_ms += per_question_ms;
                    write_attempt(
                        db.client(),
                        &session,
                        &qid,
                        answered,
                        &keys,
                        ok,
                        per_question_ms,
                        device_id,
                    )
                    .await?;
                    ui::show_verdict(out, &q, &keys, ok)?;
                    // 判分直接喂 SM-2：对 → good，错 → again + 错题计数 +1（与练习模式同口径）
                    review::on_practice_answer(db, &qid, ok, device_id).await?;
                    save_progress(
                        db.client(),
                        &session,
                        answered,
                        correct,
                        queue.served() as i64,
                        started.elapsed().as_millis() as i64,
                    )
                    .await?;
                    break;
                }
                AnswerInput::Skip => break,
                AnswerInput::Invalid(msg) => {
                    writeln!(out, "{msg}，重试（s 跳过 / q 退出）")?;
                }
                AnswerInput::Quit => {
                    break 'round;
                }
            }
        }
    }

    let elapsed_ms = started.elapsed().as_millis() as i64;
    close_session(
        db.client(),
        &session,
        answered,
        correct,
        queue.served() as i64,
        elapsed_ms,
    )
    .await?;

    if let Some(n) = hint_hit {
        writeln!(out, "\n本轮已到 {n} 题。")?;
    } else {
        writeln!(out)?;
    }
    writeln!(
        out,
        "{}",
        summary_line(answered, correct, elapsed_ms, answer_ms)
    )?;
    Ok(())
}

// ============================================================
// TUI 入口：无限模式的公开薄封装（只增不改，行内 flow 仍走原路径）
// ============================================================

/// TUI 驱动无限模式所需的状态。
#[derive(Debug, Clone)]
pub struct RandomHandle {
    pub session: RecordId,
    pub ids: Vec<RecordId>,
    pub include_images: bool,
    pub filter: QuestionFilter,
    /// 已出题数（含跳过），对应行内的 `queue.served()`
    pub served: i64,
    pub answered: i64,
    pub correct: i64,
}

/// 取候选池 + 建会话；候选为空返回 `None`。
pub async fn prepare(
    db: &Db,
    device_id: &str,
    include_images: bool,
    filter: QuestionFilter,
) -> Result<Option<RandomHandle>> {
    let ids = candidate_ids(db.client(), include_images, filter).await?;
    if ids.is_empty() {
        return Ok(None);
    }
    let session = open_session(db.client(), device_id).await?;
    Ok(Some(RandomHandle {
        session,
        ids,
        include_images,
        filter,
        served: 0,
        answered: 0,
        correct: 0,
    }))
}

/// 一题落库：attempt + SM-2（对 good / 错 again）+ 保存进度。
#[allow(clippy::too_many_arguments)]
pub async fn record(
    db: &Db,
    handle: &RandomHandle,
    question: &RecordId,
    seq: i64,
    chosen: &[String],
    correct: bool,
    elapsed_ms: i64,
    device_id: &str,
) -> Result<()> {
    write_attempt(
        db.client(),
        &handle.session,
        question,
        seq,
        chosen,
        correct,
        elapsed_ms,
        device_id,
    )
    .await?;
    review::on_practice_answer(db, question, correct, device_id).await?;
    save_progress(
        db.client(),
        &handle.session,
        handle.answered,
        handle.correct,
        handle.served,
        elapsed_ms,
    )
    .await
}

/// 收尾：会话置 `finished`。
pub async fn close(db: &Db, handle: &RandomHandle, elapsed_ms: i64) -> Result<()> {
    close_session(
        db.client(),
        &handle.session,
        handle.answered,
        handle.correct,
        handle.served,
        elapsed_ms,
    )
    .await
}

// ============================================================
// 测试
// ============================================================

#[cfg(test)]
mod tests {
    use super::*;
    use shuati_core::model::{Question, QuestionOption};
    use std::cell::Cell;
    // `use super::*` 会带进来大部分名字，但 derive 宏需要的 trait 显式写更稳
    use surrealdb::engine::any::Any;
    use surrealdb::types::{RecordId, SurrealValue};
    use surrealdb::Surreal;

    const MIGRATION_V2: &str = include_str!("../../../migrations/shuati/0002_m2_m3_m4.surql");
    /// 多用户：owner 字段（写入要带 owner，测试库也得有这张表结构）
    const MIGRATION_V4: &str = include_str!("../../../migrations/shuati/0004_auth.surql");

    /// 定序随机源：按给定序列依次返回，用尽后固定返回最后一个（避免掩掉 bug）
    fn seq_rand(values: Vec<f64>) -> impl FnMut() -> f64 {
        let cursor = Cell::new(0usize);
        let last = *values.last().expect("序列非空");
        move || {
            let i = cursor.get();
            cursor.set(i + 1);
            values.get(i).copied().unwrap_or(last)
        }
    }

    fn q(stem: &str) -> Question {
        Question {
            id: None,
            module: "常识判断".into(),
            qtype: "single".into(),
            stem: stem.into(),
            options: vec![QuestionOption {
                key: "A".into(),
                text: "甲".into(),
            }],
            answer: vec!["A".into()],
            explanation: None,
            sources: vec![],
            weight: 1,
            tags: vec![],
            images: vec![],
            hash: String::new(),
            dup_candidates: vec![],
            qid: None,
            material_id: None,
        }
    }

    // ---------------- 参数 ----------------

    #[test]
    fn parse_args_defaults_to_truly_infinite_without_images() {
        assert_eq!(
            parse_args(&[]),
            Ok(RandomArgs {
                include_images: false,
                count_hint: None,
                filter: QuestionFilter::All
            })
        );
    }

    #[test]
    fn parse_args_reads_flag_and_count_in_any_order() {
        let long = RandomArgs {
            include_images: true,
            count_hint: Some(50),
            filter: QuestionFilter::All,
        };
        assert_eq!(parse_args(&["-i".into(), "50".into()]), Ok(long.clone()));
        assert_eq!(parse_args(&["50".into(), "--images".into()]), Ok(long));
        assert_eq!(
            parse_args(&["7".into()]),
            Ok(RandomArgs {
                include_images: false,
                count_hint: Some(7),
                filter: QuestionFilter::All
            })
        );
    }

    #[test]
    fn parse_args_last_count_wins() {
        assert_eq!(
            parse_args(&["10".into(), "20".into()]),
            Ok(RandomArgs {
                include_images: false,
                count_hint: Some(20),
                filter: QuestionFilter::All
            })
        );
    }

    #[test]
    fn parse_args_reads_filter_flags() {
        assert_eq!(
            parse_args(&["--wrong".into()]),
            Ok(RandomArgs {
                include_images: false,
                count_hint: None,
                filter: QuestionFilter::Wrong
            })
        );
        assert_eq!(
            parse_args(&["-n".into(), "5".into()]),
            Ok(RandomArgs {
                include_images: false,
                count_hint: Some(5),
                filter: QuestionFilter::New
            })
        );
        // 两个过滤同时给：报错（别静默忽略其中一个）
        assert!(parse_args(&["--wrong".into(), "--new".into()]).is_err());
    }

    #[test]
    fn parse_args_rejects_unknown_input() {
        for bad in [
            vec!["-x".to_string()],
            vec!["--image".to_string()],
            vec!["abc".to_string()],
            vec!["1.5".to_string()],
            vec!["-1".to_string()],
        ] {
            assert!(parse_args(&bad).is_err(), "{bad:?} 应报用法");
        }
        // 0 题是自相矛盾的：真的无限就别写数字
        let zero = parse_args(&["0".to_string()]).expect_err("0 应报错");
        assert!(zero.contains("至少 1 题"), "{zero}");
    }

    // ---------------- 洗牌 ----------------

    #[test]
    fn shuffled_returns_permutation_without_touching_input() {
        let items = vec![1, 2, 3, 4, 5];
        let before = items.clone();
        let out = shuffled(&items, || 0.5);
        assert_eq!(items, before, "不得修改入参");
        assert_eq!(out.len(), items.len());
        let mut sorted = out.clone();
        sorted.sort();
        assert_eq!(sorted, items, "元素集合不变，只是顺序变");
    }

    #[test]
    fn shuffled_follows_injected_random_source() {
        // 恒 0.0：每次都与位置 0 交换 → 左旋一位 [1,2,3,0]
        assert_eq!(shuffled(&[0, 1, 2, 3], || 0.0), vec![1, 2, 3, 0]);
        // 恒 0.999：j 恒等于 i，等于没动
        assert_eq!(shuffled(&[0, 1, 2, 3], || 0.999), vec![0, 1, 2, 3]);
        // 定序序列能唯一定序：[a,b,c] 两次交换 j = 1, 1（i=2 上 j=(0.5*3)=1）
        let seq = vec![0.5, 2.0 / 3.0];
        // i=2: swap(2,1) → [a,c,b]；i=1: j=(0.666*2)=1 自交换 → 顺序不变
        assert_eq!(
            shuffled(&["a", "b", "c"], seq_rand(seq)),
            vec!["a", "c", "b"]
        );
    }

    #[test]
    fn shuffled_handles_empty_and_single() {
        let empty: Vec<u8> = Vec::new();
        assert!(shuffled(&empty, || 0.5).is_empty());
        assert_eq!(shuffled(&["only"], || 0.5), vec!["only"]);
    }

    #[test]
    fn pick_index_never_leaves_range() {
        assert_eq!(pick_index(0.0, 4), 0);
        assert_eq!(pick_index(1.0, 4), 3, "1.0 越界要钳住");
        assert_eq!(pick_index(-0.5, 4), 0, "负数按 0");
        assert_eq!(pick_index(f64::NAN, 4), 0, "NaN 按 0");
        assert_eq!(pick_index(0.5, 1), 0);
    }

    // ---------------- 抽题队列 ----------------

    #[test]
    fn draw_queue_serves_every_item_before_repeating() {
        let mut queue = DrawQueue::new(vec!["a", "b", "c", "d"], || 0.5);
        assert_eq!(queue.served(), 0);
        let first: Vec<&str> = (0..4).map(|_| queue.next().expect("还有题")).collect();
        assert_eq!(queue.served(), 4);
        let mut sorted = first.clone();
        sorted.sort();
        assert_eq!(sorted, vec!["a", "b", "c", "d"], "一轮之内不重复");

        // 一轮走完才重洗：同一随机源下第二轮顺序与第一轮相同
        let second: Vec<&str> = (0..4).map(|_| queue.next().expect("还有题")).collect();
        assert_eq!(first, second);
        assert_eq!(queue.served(), 8);
    }

    #[test]
    fn draw_queue_advances_in_shuffled_order() {
        // 恒 0.0 → 每轮左旋一位：[b,c,d,a]
        let mut queue = DrawQueue::new(vec!["a", "b", "c", "d"], || 0.0);
        let got: Vec<&str> = (0..6).map(|_| queue.next().expect("还有题")).collect();
        assert_eq!(got, vec!["b", "c", "d", "a", "b", "c"]);
        assert_eq!(queue.served(), 6);
    }

    #[test]
    fn draw_queue_on_empty_pool_is_done() {
        let mut queue = DrawQueue::new(Vec::<u8>::new(), || 0.5);
        assert_eq!(queue.next(), None);
        assert_eq!(queue.next(), None);
        assert_eq!(queue.served(), 0, "空池不发牌，也不记数");
    }

    // ---------------- 展示件 ----------------

    #[test]
    fn thousands_groups_by_three() {
        assert_eq!(thousands(17_773), "17,773");
        assert_eq!(thousands(28_665), "28,665");
        assert_eq!(thousands(1_000), "1,000");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(0), "0");
    }

    #[test]
    fn header_line_reports_each_image_policy() {
        assert_eq!(
            header_line(17_773, false, QuestionFilter::All),
            "全随机模式 · 可选 17,773 题（含图题已跳过）· 随时 q 结束"
        );
        assert_eq!(
            header_line(28_665, true, QuestionFilter::All),
            "全随机模式 · 可选 28,665 题（含含图题）· 随时 q 结束"
        );
    }

    #[test]
    fn fmt_clock_pads_minutes_and_handles_hours() {
        assert_eq!(fmt_clock(0), "00:00");
        assert_eq!(fmt_clock(201), "03:21");
        assert_eq!(fmt_clock(3_661), "1:01:01");
        assert_eq!(fmt_clock(-5), "00:00");
    }

    #[test]
    fn summary_line_reports_counts_rate_clock_and_average() {
        // 4 题 3 对：75.0%；用时 201 s → 03:21；逐题累计 42 s / 4 = 10.5 s
        assert_eq!(
            summary_line(4, 3, 201_000, 42_000),
            "随机结束：答 4 题 / 对 3 / 正确率 75.0% / 用时 03:21 / 平均每题 10.5 秒"
        );
        // 一题没答也不能除零
        assert_eq!(
            summary_line(0, 0, 0, 0),
            "随机结束：答 0 题 / 对 0 / 正确率 0.0% / 用时 00:00 / 平均每题 0.0 秒"
        );
    }

    #[test]
    fn question_header_replaces_the_useless_zero_total() {
        let mut buf: Vec<u8> = Vec::new();
        show_question_infinite(&mut buf, 12, 201, &q("<p>题干</p>")).expect("渲染题面");
        let text = String::from_utf8(buf).expect("输出是 UTF-8");
        assert!(text.contains("第 12 题"), "{text}");
        assert!(text.contains("已用 03:21"), "{text}");
        assert!(text.contains("[单选]"), "{text}");
        assert!(text.contains("题干"), "{text}");
        assert!(text.contains("  A 甲"), "{text}");
        assert!(!text.contains("/0"), "无限模式不该出现 /0：{text}");
    }

    // ---------------- SQL 与 v2 schema ----------------

    async fn mem_client() -> Surreal<Any> {
        let client = surrealdb::engine::any::connect("mem://")
            .await
            .expect("内存库可用");
        client
            .use_ns("shuati")
            .use_db("random_test")
            .await
            .expect("命名空间可用");
        shuati_core::db::migrate(&client)
            .await
            .expect("v1 基线失败");
        client
            .query(MIGRATION_V2)
            .await
            .expect("v2 失败")
            .check()
            .expect("v2 无错误");
        client
            .query(MIGRATION_V4)
            .await
            .expect("v4 失败")
            .check()
            .expect("v4 无错误");
        client
    }

    async fn seed(client: &Surreal<Any>, key: &str, images: &[&str]) -> RecordId {
        client
            .query(
                "CREATE type::record('question', $key) CONTENT { \
                    module: '常识判断', qtype: 'single', stem: '<p>题干</p>', \
                    options: [{ key: 'A', text: '甲' }], answer: ['A'], sources: [], weight: 1, \
                    tags: [], images: $images, hash: $key, dup_candidates: [] }",
            )
            .bind(("key", key.to_string()))
            .bind((
                "images",
                images.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            ))
            .await
            .expect("建题失败")
            .check()
            .expect("建题语句无错误");
        RecordId::new("question", key.to_string())
    }

    #[derive(Debug, SurrealValue)]
    struct SessionRow {
        id: RecordId,
        mode: String,
        status: String,
        title: Option<String>,
        module: Option<String>,
        order_mode: String,
        weighted: bool,
        question_count: i64,
        questions: Vec<RecordId>,
        cursor: i64,
        answered_count: i64,
        correct_count: i64,
        elapsed_ms: i64,
        device_id: Option<String>,
    }

    #[derive(Debug, SurrealValue)]
    struct AttemptRow {
        mode: String,
        session: Option<RecordId>,
        seq: Option<i64>,
        chosen: Vec<String>,
        correct: bool,
        elapsed_ms: i64,
    }

    /// 候选池过滤 + 会话/作答/收尾 SQL 在 v2 SCHEMAFULL 上跑一遍：
    /// 流程测试没法脱离 `Db`（要调 `note` / `review` 的公开 API），
    /// 所以 schema 契约靠这条单独兜住。
    #[tokio::test]
    async fn random_sql_matches_v2_schema() {
        let client = mem_client().await;
        let plain = seed(&client, "plain", &[]).await;
        seed(&client, "withimg", &["https://example.com/a.png"]).await;

        // 含图题默认排除，-i 才纳入；空表按 0
        assert_eq!(candidate_count(&client, false, QuestionFilter::All).await.expect("计数"), 1);
        assert_eq!(candidate_count(&client, true, QuestionFilter::All).await.expect("计数"), 2);
        assert_eq!(
            candidate_ids(&client, false, QuestionFilter::All).await.expect("取 id"),
            vec![plain.clone()]
        );
        assert_eq!(candidate_ids(&client, true, QuestionFilter::All).await.expect("取 id").len(), 2);

        // 过滤口径：--new 排除做过的；--wrong 只留在错题本里的
        assert_eq!(
            candidate_ids(&client, true, QuestionFilter::New)
                .await
                .expect("取 id")
                .len(),
            2
        );
        assert!(candidate_ids(&client, true, QuestionFilter::Wrong)
            .await
            .expect("取 id")
            .is_empty());

        let session = open_session(&client, "dev-random").await.expect("建会话");
        write_attempt(
            &client,
            &session,
            &plain,
            1,
            &["A".to_string()],
            true,
            1_500,
            "dev-random",
        )
        .await
        .expect("写作答");
        save_progress(&client, &session, 1, 1, 1, 1_500)
            .await
            .expect("回填计数");
        close_session(&client, &session, 1, 1, 1, 2_000)
            .await
            .expect("收尾");

        let sessions: Vec<SessionRow> = client
            .query(
                "SELECT id, mode, status, title, module, order_mode, weighted, \
                 question_count, questions, cursor, answered_count, correct_count, \
                 elapsed_ms, device_id FROM practice_session",
            )
            .await
            .expect("读会话失败")
            .take(0)
            .expect("解析会话失败");
        assert_eq!(sessions.len(), 1);
        let row = &sessions[0];
        assert_eq!(row.id, session);
        assert_eq!(row.mode, "random");
        assert_eq!(row.status, "finished");
        assert_eq!(row.title.as_deref(), Some("随机无限"));
        assert_eq!(row.module, None);
        assert_eq!(row.order_mode, "random");
        assert!(!row.weighted);
        assert_eq!(row.question_count, 0, "无限模式没有题量快照");
        assert!(row.questions.is_empty(), "不写队列快照");
        assert_eq!(row.cursor, 1);
        assert_eq!(row.answered_count, 1);
        assert_eq!(row.correct_count, 1);
        assert_eq!(row.elapsed_ms, 2_000);
        assert_eq!(row.device_id.as_deref(), Some("dev-random"));

        let attempts: Vec<AttemptRow> = client
            .query("SELECT mode, session, seq, chosen, correct, elapsed_ms FROM attempt")
            .await
            .expect("读作答失败")
            .take(0)
            .expect("解析作答失败");
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].mode, "random");
        assert_eq!(attempts[0].session, Some(session.clone()));
        assert_eq!(attempts[0].seq, Some(1), "seq 是 1 起已答序号");
        assert_eq!(attempts[0].chosen, vec!["A".to_string()]);
        assert!(attempts[0].correct);
        assert_eq!(attempts[0].elapsed_ms, 1_500);
    }

    #[tokio::test]
    async fn empty_table_counts_zero_instead_of_failing() {
        let client = mem_client().await;
        assert_eq!(candidate_count(&client, false, QuestionFilter::All).await.expect("计数"), 0);
        assert!(candidate_ids(&client, false, QuestionFilter::All)
            .await
            .expect("取 id")
            .is_empty());
    }
}
