#[derive(Debug, Default)]
pub struct ReportData {
    pub papers_total: usize,
    pub papers_failed: usize,
    pub questions_created: usize,
    pub questions_merged: usize,
    pub dup_flagged: usize,
    /// (文件路径, 错误信息)
    pub failures: Vec<(String, String)>,
    /// (题目 id, 疑似重复对象 id 列表)
    pub dup_pairs: Vec<(String, Vec<String>)>,
    /// 图片目录是否成功复制
    pub images_copied: bool,
}

pub fn render_markdown(data: &ReportData) -> String {
    let mut out = String::new();
    out.push_str("# 题库导入报告\n\n");
    out.push_str(&format!("- 试卷总数：{}\n", data.papers_total));
    out.push_str(&format!("- 解析失败卷数：{}\n", data.papers_failed));
    out.push_str(&format!("- 新建题目：{}\n", data.questions_created));
    out.push_str(&format!("- 合并（跨卷重复）：{}\n", data.questions_merged));
    out.push_str(&format!("- 疑似重复标记：{}\n", data.dup_flagged));
    if !data.images_copied {
        out.push_str("- ⚠️ **图片未复制**（源目录缺少 90-图片），含图题目将无法渲染\n");
    }
    out.push_str("\n## 解析失败清单\n\n");
    if data.failures.is_empty() {
        out.push_str("（无）\n");
    } else {
        for (path, err) in &data.failures {
            out.push_str(&format!("- `{path}`：{err}\n"));
        }
    }
    out.push_str("\n## 疑似重复对（人工确认后在应用内合并）\n\n");
    if data.dup_pairs.is_empty() {
        out.push_str("（无）\n");
    } else {
        for (id, dups) in &data.dup_pairs {
            out.push_str(&format!("- `{id}` ↔ {}\n", dups.join(", ")));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_counts_and_failures() {
        let data = ReportData {
            papers_total: 2,
            papers_failed: 1,
            questions_created: 10,
            questions_merged: 3,
            dup_flagged: 1,
            failures: vec![("a.md".into(), "缺少字段 年份".into())],
            dup_pairs: vec![("question:1".into(), vec!["question:2".into()])],
            images_copied: true,
        };
        let md = render_markdown(&data);
        assert!(md.contains("试卷总数：2"));
        assert!(md.contains("新建题目：10"));
        assert!(md.contains("合并（跨卷重复）：3"));
        assert!(md.contains("`a.md`：缺少字段 年份"));
        assert!(md.contains("`question:1` ↔ question:2"));
    }
}
