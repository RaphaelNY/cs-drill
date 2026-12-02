/// HTML/Markdown 题干与解析 → 终端纯文本。
/// 规则：剥标签、<img> → [图: 相对路径]、解码常见实体、折叠空白。
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(pos) = rest.find(['<', '&']) {
        out.push_str(&rest[..pos]);
        let c = rest.as_bytes()[pos];
        if c == b'<' {
            match rest[pos + 1..].find('>') {
                Some(end) => {
                    let tag = &rest[pos + 1..pos + 1 + end];
                    if let Some(s) = extract_img_src(tag) {
                        out.push_str(&format!("[图: {s}]"));
                    } else if is_block_tag(tag) {
                        out.push(' ');
                    }
                    rest = &rest[pos + 1 + end + 1..];
                }
                None => {
                    out.push_str(&rest[pos..]);
                    rest = "";
                }
            }
        } else {
            match rest[pos + 1..].find(';') {
                Some(end) if end <= 8 => {
                    let ent = &rest[pos + 1..pos + 1 + end];
                    match decode_entity(ent) {
                        Some(decoded) => out.push_str(decoded),
                        None => {
                            out.push('&');
                            out.push_str(ent);
                            out.push(';');
                        }
                    }
                    rest = &rest[pos + 1 + end + 1..];
                }
                _ => {
                    out.push('&');
                    rest = &rest[pos + 1..];
                }
            }
        }
    }
    out.push_str(rest);
    collapse_ws(&out)
}

fn extract_img_src(tag: &str) -> Option<String> {
    let name: String = tag.chars().take_while(|c| c.is_alphabetic()).collect();
    if !name.eq_ignore_ascii_case("img") {
        return None;
    }
    let pos = tag.find("src=\"")? + 5;
    let rest = &tag[pos..];
    let end = rest.find('"')?;
    Some(rest[..end].trim_start_matches("../").to_string())
}

fn is_block_tag(tag: &str) -> bool {
    let name: String = tag
        .trim_start_matches('/')
        .chars()
        .take_while(|c| c.is_alphanumeric())
        .collect();
    matches!(
        name.to_ascii_lowercase().as_str(),
        "p" | "div" | "li" | "br" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
    )
}

fn decode_entity(ent: &str) -> Option<&'static str> {
    Some(match ent {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "nbsp" => " ",
        "middot" => "·",
        _ => return None,
    })
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_p_tags_and_keeps_text() {
        assert_eq!(html_to_text("<p>第一段</p><p>第二段</p>"), "第一段 第二段");
    }

    #[test]
    fn img_becomes_placeholder_with_relative_path() {
        assert_eq!(
            html_to_text(r#"<p>看<img src="../90-图片/题目图/a.jpg" />这里</p>"#),
            "看[图: 90-图片/题目图/a.jpg]这里"
        );
    }

    #[test]
    fn decodes_entities() {
        assert_eq!(html_to_text("a &gt; b &amp; c"), "a > b & c");
        assert_eq!(html_to_text("&nbsp;缩进"), "缩进");
    }

    #[test]
    fn collapses_whitespace_and_newlines() {
        assert_eq!(html_to_text("甲\n\n  乙\t丙"), "甲 乙 丙");
    }

    #[test]
    fn plain_text_untouched() {
        assert_eq!(html_to_text("下列说法正确的是："), "下列说法正确的是：");
    }

    #[test]
    fn unknown_entity_kept_as_is() {
        assert_eq!(html_to_text("a &foo; b"), "a &foo; b");
    }
}
