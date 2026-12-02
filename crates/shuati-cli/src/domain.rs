//! 练习域逻辑：判分、输入解析、抽题、会话状态机。全部纯内存，可单测。

use shuati_core::model::Question;
use std::collections::BTreeSet;

/// 用户在单题上的输入解析结果
#[derive(Debug, Clone, PartialEq)]
pub enum AnswerInput {
    Choices(Vec<String>),
    Skip,
    Quit,
    Invalid(String),
}

/// 解析单行输入："ac"→["A","C"]；"s"→Skip；"q"/"quit"→Quit
pub fn parse_answer_input(line: &str) -> AnswerInput {
    let t = line.trim();
    if t.is_empty() {
        return AnswerInput::Invalid("空输入".into());
    }
    if t.eq_ignore_ascii_case("s") || t == "跳过" {
        return AnswerInput::Skip;
    }
    if t.eq_ignore_ascii_case("q") || t.eq_ignore_ascii_case("quit") || t == "退出" {
        return AnswerInput::Quit;
    }
    let up: Vec<String> = t
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_uppercase().to_string())
        .collect();
    if up.iter().all(|c| c.chars().all(|x| x.is_ascii_alphabetic())) {
        // 去重保序
        let mut seen = BTreeSet::new();
        let keys: Vec<String> = up.into_iter().filter(|c| seen.insert(c.clone())).collect();
        if keys.iter().all(|k| k.len() == 1) {
            return AnswerInput::Choices(keys);
        }
    }
    AnswerInput::Invalid(format!("无法识别: {t}"))
}

/// 判分：所选 key 集合 == 答案集合（单选/多选/判断同一逻辑）
pub fn grade(q: &Question, chosen: &[String]) -> bool {
    let a: BTreeSet<&str> = q.answer.iter().map(|s| s.as_str()).collect();
    let c: BTreeSet<&str> = chosen.iter().map(|s| s.as_str()).collect();
    a == c && !a.is_empty()
}

/// 所选 key 对应的选项文本（用于显示"你选了什么"）
pub fn chosen_texts<'a>(q: &'a Question, chosen: &[String]) -> Vec<&'a str> {
    chosen
        .iter()
        .filter_map(|k| q.options.iter().find(|o| &o.key == k))
        .map(|o| o.text.as_str())
        .collect()
}

/// 加权不放回抽题。weights[i] ≤ 0 的条目视为 0。
/// `rand` 返回 [0,1) 均匀随机数（测试注入确定性序列）。
pub fn pick_weighted(
    n: usize,
    weights: &[u32],
    mut rand: impl FnMut() -> f64,
) -> Vec<usize> {
    let total: f64 = weights.iter().map(|w| *w as f64).sum();
    if total <= 0.0 || n == 0 {
        return Vec::new();
    }
    let mut pool: Vec<(usize, f64)> = weights
        .iter()
        .enumerate()
        .map(|(i, w)| (i, *w as f64))
        .collect();
    let mut out = Vec::new();
    for _ in 0..n.min(weights.len()) {
        let mut r = rand() * pool.iter().map(|(_, w)| w).sum::<f64>();
        let mut picked = pool.len() - 1;
        for (slot, (_idx, w)) in pool.iter().enumerate() {
            if r < *w {
                picked = slot;
                break;
            }
            r -= w;
        }
        out.push(pool[picked].0);
        pool.remove(picked);
        let _ = total;
    }
    out
}

/// 练习会话状态机（DB 无关；问题以 id 字符串表示，展示时另查）
#[derive(Debug, Clone)]
pub struct Session {
    pub question_ids: Vec<String>,
    pub cursor: usize,
    pub answered: usize,
    pub correct: usize,
    pub started: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    /// 需要展示第 idx 题（None = 已结束）
    Show(usize),
    Finished { answered: usize, correct: usize },
}

impl Session {
    pub fn new(question_ids: Vec<String>) -> Self {
        Session {
            question_ids,
            cursor: 0,
            answered: 0,
            correct: 0,
            started: true,
        }
    }

    pub fn current(&self) -> Option<usize> {
        (self.cursor < self.question_ids.len()).then_some(self.cursor)
    }

    /// 答完当前题（skipped 表示跳过不计对错）
    pub fn advance(&mut self, was_correct: Option<bool>) -> SessionEvent {
        if let Some(c) = was_correct {
            self.answered += 1;
            if c {
                self.correct += 1;
            }
        }
        self.cursor += 1;
        match self.current() {
            Some(i) => SessionEvent::Show(i),
            None => SessionEvent::Finished {
                answered: self.answered,
                correct: self.correct,
            },
        }
    }

    pub fn quit(&mut self) -> SessionEvent {
        self.cursor = self.question_ids.len();
        SessionEvent::Finished {
            answered: self.answered,
            correct: self.correct,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shuati_core::model::QuestionOption;

    fn q(answer: &[&str], opts: &[(&str, &str)]) -> Question {
        Question {
            id: None,
            module: "m".into(),
            qtype: "single".into(),
            stem: String::new(),
            options: opts
                .iter()
                .map(|(k, t)| QuestionOption {
                    key: k.to_string(),
                    text: t.to_string(),
                })
                .collect(),
            answer: answer.iter().map(|s| s.to_string()).collect(),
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

    #[test]
    fn parse_single_and_multi_letters() {
        assert_eq!(parse_answer_input("a"), AnswerInput::Choices(vec!["A".into()]));
        assert_eq!(
            parse_answer_input("AC"),
            AnswerInput::Choices(vec!["A".into(), "C".into()])
        );
        assert_eq!(
            parse_answer_input("c a"),
            AnswerInput::Choices(vec!["C".into(), "A".into()])
        );
    }

    #[test]
    fn parse_skip_quit_and_invalid() {
        assert_eq!(parse_answer_input("s"), AnswerInput::Skip);
        assert_eq!(parse_answer_input("q"), AnswerInput::Quit);
        assert_eq!(parse_answer_input("quit"), AnswerInput::Quit);
        assert!(matches!(parse_answer_input("1"), AnswerInput::Invalid(_)));
        assert!(matches!(parse_answer_input(""), AnswerInput::Invalid(_)));
        assert!(matches!(parse_answer_input("你好"), AnswerInput::Invalid(_)));
    }

    #[test]
    fn grade_covers_single_multi_judge() {
        let single = q(&["A"], &[("A", "甲"), ("B", "乙")]);
        assert!(grade(&single, &["A".into()]));
        assert!(!grade(&single, &["B".into()]));

        let multi = q(&["A", "C"], &[("A", "x"), ("B", "y"), ("C", "z")]);
        assert!(grade(&multi, &["C".into(), "A".into()]));
        assert!(!grade(&multi, &["A".into()]));
        assert!(!grade(&multi, &["A".into(), "B".into()]));

        let judge = q(&["B"], &[("A", "正确"), ("B", "错误")]);
        assert!(grade(&judge, &["B".into()]));
        assert!(!grade(&judge, &[]));
    }

    #[test]
    fn grade_false_when_answer_empty() {
        let bad = q(&[], &[("A", "x")]);
        assert!(!grade(&bad, &["A".into()]));
    }

    #[test]
    fn chosen_texts_maps_keys() {
        let multi = q(&["A", "C"], &[("A", "x"), ("B", "y"), ("C", "z")]);
        assert_eq!(chosen_texts(&multi, &["A".into(), "C".into()]), vec!["x", "z"]);
    }

    #[test]
    fn pick_weighted_favors_heavy_and_never_repeats() {
        // 权重 [1,1,8]：rand=0.5 → 第一轮 r=5，走完两个 1 后落入 idx2 区间 [2,10)
        let picks = pick_weighted(3, &[1, 1, 8], || 0.5);
        assert_eq!(picks[0], 2);
        assert_eq!(picks.len(), 3);
        let mut sorted = picks.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), 3, "不放回：不应重复");

        // 全部 0 权重 → 空
        assert!(pick_weighted(2, &[0, 0], || 0.5).is_empty());
        // 数量超过池子 → 截断为池大小
        assert_eq!(pick_weighted(99, &[1, 1], || 0.5).len(), 2);
    }

    #[test]
    fn session_flow_until_finish() {
        let mut s = Session::new(vec!["a".into(), "b".into()]);
        assert_eq!(s.current(), Some(0));
        assert_eq!(s.advance(Some(true)), SessionEvent::Show(1));
        assert_eq!(
            s.advance(Some(false)),
            SessionEvent::Finished {
                answered: 2,
                correct: 1
            }
        );
        assert_eq!(s.current(), None);
    }

    #[test]
    fn session_skip_does_not_count() {
        let mut s = Session::new(vec!["a".into(), "b".into()]);
        s.advance(None);
        assert_eq!(s.answered, 0);
        assert_eq!(s.correct, 0);
    }

    #[test]
    fn session_quit_marks_finished() {
        let mut s = Session::new(vec!["a".into(), "b".into(), "c".into()]);
        s.advance(Some(true));
        assert_eq!(
            s.quit(),
            SessionEvent::Finished {
                answered: 1,
                correct: 1
            }
        );
    }
}
