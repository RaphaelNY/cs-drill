use serde::{Deserialize, Serialize};
use surrealdb::types::{RecordId, SurrealValue};

/// 「含图」标签：`images` 非空即打上，用来在终端刷题时跳过渲染不了的图。
///
/// 单一真源在这里：导入器写入时打标、CLI 的 `retag` 回填历史数据、随机模式按它过滤。
/// 值本身是给人看的标签，不要随意改名（题库里已经存成数据）。
pub const TAG_HAS_IMAGE: &str = "含图";

/// 保证 `tags` 里「含图」标签的存废与 `has_images` 一致，其余标签保持原顺序。
///
/// 幂等：已经正确时不做任何改动。
pub fn ensure_image_tag(tags: &mut Vec<String>, has_images: bool) {
    let present = tags.iter().any(|t| t == TAG_HAS_IMAGE);
    match (has_images, present) {
        (true, false) => tags.push(TAG_HAS_IMAGE.to_string()),
        (false, true) => tags.retain(|t| t != TAG_HAS_IMAGE),
        _ => {}
    }
}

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
    /// 所属材料标识（材料文本哈希）；无材料为 None。疑似重复检测时排除同材料兄弟题。
    pub material_id: Option<i64>,
}

impl Question {
    /// 是否含图（以 `images` 字段为准：导入时文本里的 `<img>` 已抽到该字段）
    pub fn has_images(&self) -> bool {
        !self.images.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_image_tag_adds_keeps_order_and_is_idempotent() {
        let mut tags = vec!["数学运算".to_string()];
        ensure_image_tag(&mut tags, true);
        assert_eq!(tags, vec!["数学运算", TAG_HAS_IMAGE]);
        // 再来一次不该重复
        ensure_image_tag(&mut tags, true);
        assert_eq!(tags, vec!["数学运算", TAG_HAS_IMAGE]);
    }

    #[test]
    fn ensure_image_tag_removes_when_no_images() {
        let mut tags = vec!["数学运算".to_string(), TAG_HAS_IMAGE.to_string(), "易错".to_string()];
        ensure_image_tag(&mut tags, false);
        assert_eq!(tags, vec!["数学运算", "易错"]);
        // 本来就没有时不 panic、不改顺序
        let mut tags = vec!["易错".to_string()];
        ensure_image_tag(&mut tags, false);
        assert_eq!(tags, vec!["易错"]);
    }
}
