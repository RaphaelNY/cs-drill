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
    // "（ ）" "( )" "（　）" "____" 等占位差异归一为空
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::QuestionOption;

    fn opt(key: &str, text: &str) -> QuestionOption {
        QuestionOption {
            key: key.into(),
            text: text.into(),
        }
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
        // 选项乱序：opts1 答案 A(甲)，opts2 答案 B(甲)，答案文本相同 → 同一 hash
        let a = content_hash("题干", &opts1, &["A".into()]);
        let b = content_hash("题干", &opts2, &["B".into()]);
        assert_eq!(a, b);
    }

    #[test]
    fn different_answer_text_differs() {
        let opts = vec![opt("A", "甲"), opt("B", "乙")];
        let a = content_hash("题干", &opts, &["A".into()]);
        let b = content_hash("题干", &opts, &["B".into()]);
        assert_ne!(a, b);
    }

    #[test]
    fn whitespace_and_blank_placeholder() {
        let a = content_hash("题目  内容\n____  结束", &[opt("A", "x")], &["A".into()]);
        let b = content_hash("题目 内容 （ ） 结束", &[opt("A", "x")], &["A".into()]);
        assert_eq!(a, b);
    }
}
