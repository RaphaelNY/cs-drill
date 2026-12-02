//! 题目检索：`search <关键词> [N]`，默认扫题干 + 标签，`-o` 追加选项文本。
//!
//! # 为什么是现算扫描而不是全文索引
//! 实测（线上 28,665 题，4.0.1）：题干扫描约 460 ms，追加选项扫描约 3.4 s（选项是数组，
//! `array::any` 要逐条走）。个人使用，偶发检索半秒完全可接受，所以一期不上 FTS；
//! 等题库规模或检索频率上来，再按 `docs/plan` 的推迟项补 `DEFINE ANALYZER` + SEARCH 索引。
//! 选项文本默认不扫，需要时显式 `-o`，让人自己决定要不要付那几秒。

use crate::db::Db;
use crate::render::html_to_text;
use anyhow::Result;
use shuati_core::model::Question;
use std::io::Write;
use std::time::Instant;
use surrealdb::engine::any::Any;
use surrealdb::Surreal;

/// `search` 的参数
#[derive(Debug, Clone, PartialEq)]
pub struct SearchArgs {
    pub keyword: String,
    pub limit: usize,
    pub include_options: bool,
}

/// 一条命中
#[derive(Debug, Clone)]
pub struct Hit {
    pub question: Question,
    /// `-o` 模式下命中的选项（形如 `B. 长征系列`）；题干/标签已命中时为 None
    pub option_hit: Option<String>,
}

/// 解析参数：`[-o] <关键词...> [N]`
///
/// - `-o` / `--options`：连选项文本一起扫
/// - 末尾纯数字：条数上限（默认 15，钳在 1..=100）
/// - 其余按空格拼回关键词（题干里出现空格很正常）
pub fn parse_args(args: &[String]) -> Result<SearchArgs, String> {
    let mut include_options = false;
    let mut words: Vec<String> = Vec::new();
    for a in args {
        match a.as_str() {
            "-o" | "--options" => include_options = true,
            other => words.push(other.to_string()),
        }
    }
    let mut limit = 15usize;
    if words.len() > 1 {
        if let Ok(n) = words.last().expect("非空").parse::<usize>() {
            limit = n.clamp(1, 100);
            words.pop();
        }
    }
    let keyword = words.join(" ");
    let keyword = keyword.trim().to_string();
    if keyword.is_empty() {
        return Err("用法：search [-o] <关键词> [条数]（-o 连选项文本一起扫，较慢）".into());
    }
    Ok(SearchArgs {
        keyword,
        limit,
        include_options,
    })
}

/// 围绕命中处截一段预览：关键词在文本里时把窗口移过去，否则取开头。
pub fn match_preview(text: &str, keyword: &str, max_chars: usize) -> String {
    let flat = text.replace(['\r', '\n'], " ");
    let t = flat.trim();
    if t.chars().count() <= max_chars {
        return t.to_string();
    }
    let lower = t.to_lowercase();
    let kw = keyword.to_lowercase();
    match lower.find(&kw) {
        Some(byte_pos) => {
            // 命中处前面留 1/4 窗口做上下文
            let hit_char = lower[..byte_pos].chars().count();
            let lead = max_chars / 4;
            let start = hit_char.saturating_sub(lead);
            let slice: String = t.chars().skip(start).take(max_chars).collect();
            if start == 0 {
                format!("{slice}…")
            } else {
                format!("…{slice}…")
            }
        }
        None => {
            let head: String = t.chars().take(max_chars).collect();
            format!("{head}…")
        }
    }
}

/// 检索并打印
pub async fn flow(db: &Db, args: &[String], out: &mut impl Write) -> Result<()> {
    flow_on(db.client(), args, out).await
}

async fn flow_on(client: &Surreal<Any>, args: &[String], out: &mut impl Write) -> Result<()> {
    let parsed = match parse_args(args) {
        Ok(p) => p,
        Err(msg) => {
            writeln!(out, "{msg}")?;
            return Ok(());
        }
    };
    let started = Instant::now();
    let hits = search_on(client, &parsed).await?;
    let elapsed = started.elapsed().as_millis();
    let scope = if parsed.include_options {
        "题干 + 标签 + 选项"
    } else {
        "题干 + 标签"
    };
    if hits.is_empty() {
        writeln!(
            out,
            "没有命中「{}」（范围：{scope}，用时 {elapsed} ms）。",
            parsed.keyword
        )?;
        if !parsed.include_options {
            writeln!(out, "提示：加 -o 可以把选项文本也扫一遍（较慢）。")?;
        }
        return Ok(());
    }
    writeln!(out)?;
    crate::ui::rule(
        out,
        &format!("检索「{}」", parsed.keyword),
        &format!("{} 题 · {scope} · {elapsed} ms", hits.len()),
    )?;
    for (i, hit) in hits.iter().enumerate() {
        writeln!(
            out,
            "  {} {} {}",
            crate::ui::paint(crate::ui::Tone::Accent, &format!("{:>2}.", i + 1)),
            crate::ui::paint(
                crate::ui::Tone::Dim,
                &format!("[{}]", hit.question.module)
            ),
            match_preview(&html_to_text(&hit.question.stem), &parsed.keyword, 68)
        )?;
        if let Some(opt) = &hit.option_hit {
            writeln!(
                out,
                "      {} {}",
                crate::ui::paint(crate::ui::Tone::Dim, "选项命中"),
                opt
            )?;
        }
    }
    if hits.len() == parsed.limit {
        writeln!(
            out,
            "（只显示前 {} 条，可加更大的条数，如 search {} 50）",
            parsed.limit, parsed.keyword
        )?;
    }
    Ok(())
}

/// 公开检索（流程之外也可能用）
pub async fn search(db: &Db, args: &SearchArgs) -> Result<Vec<Hit>> {
    search_on(db.client(), args).await
}

async fn search_on(client: &Surreal<Any>, args: &SearchArgs) -> Result<Vec<Hit>> {
    let kw = args.keyword.to_lowercase();
    let sql = if args.include_options {
        "SELECT * FROM question \
         WHERE string::contains(string::lowercase(stem), $kw) \
            OR array::any(tags, |$t| string::contains(string::lowercase($t), $kw)) \
            OR array::any(options, |$o| string::contains(string::lowercase($o.text), $kw)) \
         ORDER BY weight DESC LIMIT $n"
    } else {
        "SELECT * FROM question \
         WHERE string::contains(string::lowercase(stem), $kw) \
            OR array::any(tags, |$t| string::contains(string::lowercase($t), $kw)) \
         ORDER BY weight DESC LIMIT $n"
    };
    let questions: Vec<Question> = client
        .query(sql)
        .bind(("kw", kw.clone()))
        .bind(("n", i64::try_from(args.limit).unwrap_or(15)))
        .await?
        .take(0)?;

    Ok(questions
        .into_iter()
        .map(|question| {
            let hit_by_stem = question.stem.to_lowercase().contains(&kw)
                || question.tags.iter().any(|t| t.to_lowercase().contains(&kw));
            let option_hit = if args.include_options && !hit_by_stem {
                question
                    .options
                    .iter()
                    .find(|o| o.text.to_lowercase().contains(&kw))
                    .map(|o| {
                        format!(
                            "{}. {}",
                            o.key,
                            match_preview(&html_to_text(&o.text), &args.keyword, 56)
                        )
                    })
            } else {
                None
            };
            Hit { question, option_hit }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    const MIGRATION_V2: &str = include_str!("../../../migrations/shuati/0002_m2_m3_m4.surql");

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_args_reads_keyword_limit_and_flag() {
        let a = parse_args(&args(&["洲际导弹"])).expect("合法");
        assert_eq!(a.keyword, "洲际导弹");
        assert_eq!(a.limit, 15);
        assert!(!a.include_options);

        // 末尾数字是条数，其余是关键词（关键词里可以有空格）
        let a = parse_args(&args(&["2023 联考", "50"])).expect("合法");
        assert_eq!(a.keyword, "2023 联考");
        assert_eq!(a.limit, 50);

        // -o 位置任意
        let a = parse_args(&args(&["-o", "长征", "3"])).expect("合法");
        assert!(a.include_options);
        assert_eq!(a.keyword, "长征");
        assert_eq!(a.limit, 3);
    }

    #[test]
    fn parse_args_clamps_limit_and_rejects_empty() {
        assert_eq!(parse_args(&args(&["x", "0"])).expect("合法").limit, 1);
        assert_eq!(parse_args(&args(&["x", "9999"])).expect("合法").limit, 100);
        assert!(parse_args(&args(&[])).is_err());
        assert!(parse_args(&args(&["-o"])).is_err(), "只有开关没有关键词");
        assert!(parse_args(&args(&["   "])).is_err());
    }

    #[test]
    fn match_preview_centers_on_hit() {
        let text = "前面很长很长很长很长很长很长很长很长很长很长然后出现长征两个字后面还有很长很长很长";
        let p = match_preview(text, "长征", 12);
        assert!(p.contains("长征"), "{p}");
        assert!(p.starts_with('…') || p.ends_with('…'));

        // 短文本原样返回，不加省略号
        assert_eq!(match_preview("长征", "长征", 20), "长征");
        // 没命中就取开头
        let p = match_preview(text, "不存在", 6);
        assert!(p.starts_with("前面很长"), "{p}");
        assert!(p.ends_with('…'), "{p}");
    }

    async fn mem_client() -> Surreal<Any> {
        let client = surrealdb::engine::any::connect("mem://")
            .await
            .expect("内存库可用");
        client
            .use_ns("shuati")
            .use_db("search_test")
            .await
            .expect("命名空间可用");
        shuati_core::db::migrate(&client)
            .await
            .expect("v1 基线应用失败");
        client
            .query(MIGRATION_V2)
            .await
            .expect("v2 应用失败")
            .check()
            .expect("v2 无错误");
        client
    }

    async fn seed(client: &Surreal<Any>, key: &str, stem: &str, option_b: &str, tag: &str) {
        client
            .query(
                "CREATE type::record('question', $key) CONTENT { \
                    module: '常识判断', qtype: 'single', stem: $stem, \
                    options: [{ key: 'A', text: '甲' }, { key: 'B', text: $opt }], \
                    answer: ['A'], sources: [], weight: 1, tags: [$tag], images: [], \
                    hash: $key, dup_candidates: [] }",
            )
            .bind(("key", key.to_string()))
            .bind(("stem", stem.to_string()))
            .bind(("opt", option_b.to_string()))
            .bind(("tag", tag.to_string()))
            .await
            .expect("建题失败")
            .check()
            .expect("建题无错误");
    }

    fn key_of(hit: &Hit) -> String {
        db::rid_key(hit.question.id.as_ref().expect("有 id"))
    }

    #[tokio::test]
    async fn search_matches_stem_and_tags_but_not_options_by_default() {
        let client = mem_client().await;
        seed(&client, "s1", "<p>洲际导弹通常指射程大于 8000 公里的导弹</p>", "长征", "军事").await;
        seed(&client, "s2", "<p>长征系列运载火箭</p>", "东风", "航天").await;
        seed(&client, "s3", "<p>某单位举办体育比赛</p>", "长征", "数学运算").await;

        let hits = search_on(
            &client,
            &SearchArgs {
                keyword: "长征".into(),
                limit: 15,
                include_options: false,
            },
        )
        .await
        .expect("检索");
        // s2 题干命中；s3 只有选项命中 → 默认不算
        assert_eq!(hits.len(), 1, "命中 {}", hits.len());
        assert_eq!(key_of(&hits[0]), "question:s2");

        // 标签命中
        let hits = search_on(
            &client,
            &SearchArgs {
                keyword: "军事".into(),
                limit: 15,
                include_options: false,
            },
        )
        .await
        .expect("标签检索");
        assert_eq!(hits.len(), 1);
        assert_eq!(key_of(&hits[0]), "question:s1");
    }

    #[tokio::test]
    async fn search_with_options_flag_marks_option_hits() {
        let client = mem_client().await;
        seed(&client, "o1", "<p>某单位举办体育比赛</p>", "长征", "数学运算").await;

        let hits = search_on(
            &client,
            &SearchArgs {
                keyword: "长征".into(),
                limit: 15,
                include_options: true,
            },
        )
        .await
        .expect("检索");
        assert_eq!(hits.len(), 1);
        let opt = hits[0].option_hit.as_deref().expect("应标注选项命中");
        assert!(opt.contains("长征"), "{opt}");
        assert!(opt.starts_with("B. "), "{opt}");
    }

    #[tokio::test]
    async fn flow_prints_usage_and_empty_state() {
        let client = mem_client().await;

        let mut out = Vec::new();
        flow_on(&client, &[], &mut out).await.expect("无参数");
        assert!(String::from_utf8(out).unwrap().contains("用法：search"));

        let mut out = Vec::new();
        flow_on(&client, &args(&["不存在的词"]), &mut out)
            .await
            .expect("空结果");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("没有命中"), "{text}");
    }

}
