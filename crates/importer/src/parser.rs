use regex::Regex;
use shuati_core::model::QuestionOption;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ParseError {
    #[error("frontmatter 缺失或字段不全: {0}")]
    Frontmatter(String),
    #[error("第 {0} 题解析失败: {1}")]
    Question(i64, String),
}

#[derive(Debug, Clone)]
pub struct ParsedQuestion {
    pub seq: i64,
    pub qid: Option<i64>,
    pub tag: Option<String>,
    pub stem: String,
    pub options: Vec<QuestionOption>,
    pub answer: Vec<String>,
    pub explanation: Option<String>,
    pub images: Vec<String>,
    /// 所属材料的标识（材料文本的哈希）；无材料的题为 None。
    /// 用于疑似重复检测时排除"同材料兄弟题"。
    pub material_id: Option<i64>,
}

#[derive(Debug)]
pub struct ParsedPaper {
    pub title: String,
    pub year: i64,
    pub region: String,
    pub module: String,
    pub questions: Vec<ParsedQuestion>,
    /// 解析失败的题目：(题号, 错误)。单题失败不影响同卷其他题入库。
    pub failed: Vec<(i64, String)>,
}

pub fn parse_paper(md: &str) -> Result<ParsedPaper, ParseError> {
    let (fm, body) = split_frontmatter(md)?;
    let meta = parse_frontmatter(&fm)?;

    let re_material = Regex::new(r"^##\s*材料").unwrap();
    let re_qhead = Regex::new(r"^#{2,3}\s*第\s*(\d+)\s*题").unwrap();
    let re_sub = Regex::new(r"<sub>\s*qid\s*(\d+)\s*·\s*(.+?)\s*</sub>").unwrap();

    let mut questions: Vec<ParsedQuestion> = Vec::new();
    let mut failed: Vec<(i64, String)> = Vec::new();
    let mut material: Vec<String> = Vec::new();
    let mut in_material = false;
    let mut cur: Option<QuestionBuilder> = None;

    let flush = |qb: QuestionBuilder,
                     questions: &mut Vec<ParsedQuestion>,
                     failed: &mut Vec<(i64, String)>| {
        let seq = qb.seq;
        match qb.build() {
            Ok(q) => questions.push(q),
            Err(e) => failed.push((seq, e.to_string())),
        }
    };

    for line in body.lines() {
        if re_material.is_match(line) {
            if let Some(qb) = cur.take() {
                flush(qb, &mut questions, &mut failed);
            }
            in_material = true;
            material.clear();
            continue;
        }
        if let Some(caps) = re_qhead.captures(line) {
            if let Some(qb) = cur.take() {
                flush(qb, &mut questions, &mut failed);
            }
            in_material = false;
            let seq: i64 = caps[1]
                .parse()
                .map_err(|_| ParseError::Question(0, format!("题号无法解析: {line}")))?;
            let (qid, tag) = match re_sub.captures(line) {
                Some(c) => (
                    c[1].parse::<i64>().ok(),
                    Some(c[2].trim().to_string()),
                ),
                None => (None, None),
            };
            cur = Some(QuestionBuilder::new(seq, qid, tag, material.clone()));
            continue;
        }
        if in_material {
            material.push(line.to_string());
            continue;
        }
        if let Some(qb) = cur.as_mut() {
            qb.push_line(line);
        }
        // 卷首标题与引用行（# 标题、> 摘要）忽略
    }
    if let Some(qb) = cur.take() {
        flush(qb, &mut questions, &mut failed);
    }

    Ok(ParsedPaper {
        title: meta.title,
        year: meta.year,
        region: meta.region,
        module: meta.module,
        questions,
        failed,
    })
}

struct Meta {
    title: String,
    year: i64,
    region: String,
    module: String,
}

fn split_frontmatter(md: &str) -> Result<(String, String), ParseError> {
    let trimmed = md.trim_start();
    if !trimmed.starts_with("---") {
        return Err(ParseError::Frontmatter("缺少起始 ---".into()));
    }
    let rest = &trimmed[3..];
    let end = rest
        .find("\n---")
        .ok_or_else(|| ParseError::Frontmatter("缺少结束 ---".into()))?;
    let fm = rest[..end].to_string();
    let body = rest[end + 4..].to_string();
    Ok((fm, body))
}

fn parse_frontmatter(fm: &str) -> Result<Meta, ParseError> {
    let mut map = std::collections::HashMap::new();
    for line in fm.lines() {
        let line = line.trim();
        if line.is_empty() || line == "---" {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let value = v.trim().trim_matches('"').to_string();
            map.insert(k.trim().to_string(), value);
        }
    }
    let get = |key: &str| -> Result<String, ParseError> {
        map.get(key)
            .cloned()
            .ok_or_else(|| ParseError::Frontmatter(format!("缺少字段 {key}")))
    };
    let title = get("试卷")?;
    let region = get("地区")?;
    let module = get("模块")?;
    let year: i64 = get("年份")?
        .parse()
        .map_err(|_| ParseError::Frontmatter("年份不是数字".into()))?;
    Ok(Meta {
        title,
        year,
        region,
        module,
    })
}

#[derive(Debug, PartialEq)]
enum QState {
    Stem,
    Options,
    Explanation,
}

struct QuestionBuilder {
    seq: i64,
    qid: Option<i64>,
    tag: Option<String>,
    material: Vec<String>,
    stem_lines: Vec<String>,
    options: Vec<QuestionOption>,
    checked: Vec<String>,
    answer_line: Option<Vec<String>>,
    explanation_lines: Vec<String>,
    state: QState,
}

impl QuestionBuilder {
    fn new(seq: i64, qid: Option<i64>, tag: Option<String>, material: Vec<String>) -> Self {
        Self {
            seq,
            qid,
            tag,
            material,
            stem_lines: Vec::new(),
            options: Vec::new(),
            checked: Vec::new(),
            answer_line: None,
            explanation_lines: Vec::new(),
            state: QState::Stem,
        }
    }

    fn push_line(&mut self, line: &str) {
        let re_option = Regex::new(r"^- \*\*([A-Z])\*\*\.\s?(.*)$").unwrap();
        let re_answer = Regex::new(r"^\*\*答案\*\*：\s*([A-Z]+)").unwrap();

        if let Some(caps) = re_option.captures(line) {
            self.state = QState::Options;
            let key = caps[1].to_string();
            let mut text = caps[2].trim().to_string();
            // 行尾全角空格 + ✅ 为正确标记
            if let Some(stripped) = text.strip_suffix('✅') {
                text = stripped.trim_end().to_string();
                self.checked.push(key.clone());
            }
            self.options.push(QuestionOption { key, text });
            return;
        }
        if let Some(caps) = re_answer.captures(line) {
            self.answer_line = Some(caps[1].chars().map(|c| c.to_string()).collect());
            return;
        }
        if line.trim() == "**官方解析**" {
            self.state = QState::Explanation;
            return;
        }
        if line.trim() == "---" {
            return;
        }
        match self.state {
            QState::Stem => self.stem_lines.push(line.to_string()),
            QState::Explanation => self.explanation_lines.push(line.to_string()),
            QState::Options => {}
        }
    }

    fn build(self) -> Result<ParsedQuestion, ParseError> {
        let answer = match self.answer_line {
            Some(a) if !a.is_empty() => a,
            _ if !self.checked.is_empty() => self.checked.clone(),
            _ => {
                return Err(ParseError::Question(
                    self.seq,
                    "缺少答案行且无 ✅ 标记".into(),
                ))
            }
        };

        let own_stem = trim_blank_lines(&self.stem_lines).join("\n");
        let material_text = trim_blank_lines(&self.material).join("\n");
        let material_id = if material_text.is_empty() {
            None
        } else {
            use std::collections::hash_map::DefaultHasher;
            use std::hash::{Hash, Hasher};
            let mut h = DefaultHasher::new();
            material_text.hash(&mut h);
            Some(h.finish() as i64)
        };
        let stem = if material_text.is_empty() {
            own_stem
        } else if own_stem.is_empty() {
            material_text
        } else {
            format!("{material_text}\n\n---\n\n{own_stem}")
        };

        let explanation_raw = trim_blank_lines(&self.explanation_lines).join("\n");
        let explanation = if explanation_raw.is_empty() {
            None
        } else {
            Some(explanation_raw)
        };

        let mut images = Vec::new();
        let stem = rewrite_images(&stem, &mut images);
        let options = self
            .options
            .into_iter()
            .map(|mut o| {
                o.text = rewrite_images(&o.text, &mut images);
                o
            })
            .collect();
        let explanation = explanation.map(|e| rewrite_images(&e, &mut images));

        Ok(ParsedQuestion {
            seq: self.seq,
            qid: self.qid,
            tag: self.tag,
            stem,
            options,
            answer,
            explanation,
            images,
            material_id,
        })
    }
}

fn trim_blank_lines(lines: &[String]) -> Vec<String> {
    let start = lines.iter().position(|l| !l.trim().is_empty());
    let end = lines.iter().rposition(|l| !l.trim().is_empty());
    match (start, end) {
        (Some(s), Some(e)) => lines[s..=e].to_vec(),
        _ => Vec::new(),
    }
}

/// 把 `../90-图片/xxx` 改写为 `images/xxx` 并收集
fn rewrite_images(text: &str, images: &mut Vec<String>) -> String {
    let re = Regex::new(r#"<img[^>]*src="\.\./90-图片/([^"]+)"[^>]*/?>"#).unwrap();
    re.replace_all(text, |caps: &regex::Captures| {
        let path = format!("images/{}", &caps[1]);
        if !images.contains(&path) {
            images.push(path.clone());
        }
        caps[0]
            .replace(&format!("../90-图片/{}", &caps[1]), &path)
    })
    .into_owned()
}
