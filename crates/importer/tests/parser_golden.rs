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

#[test]
fn bad_question_skipped_good_questions_kept() {
    let md = r#"---
试卷: "2021年容错测试卷"
地区: "测试"
年份: "2021"
模块: "常识判断"
---

# 2021年容错测试卷

## 第 1 题　<sub>qid 2001 · 法律常识</sub>

好题题干。

- **A**. 甲　✅
- **B**. 乙

**答案**：A

**官方解析**

好题解析。

---

## 第 2 题　<sub>qid 2002 · 法律常识</sub>

坏题：没有答案行也没有勾。

- **A**. 甲
- **B**. 乙

**官方解析**

坏题解析。

---

## 第 3 题　<sub>qid 2003 · 人文常识</sub>

又一好题。

- **A**. 甲
- **B**. 乙　✅

**答案**：B

**官方解析**

解析。
"#;
    let paper = parse_paper(md).expect("整卷不应因单题失败而失败");
    assert_eq!(paper.questions.len(), 2);
    assert_eq!(paper.questions[0].qid, Some(2001));
    assert_eq!(paper.questions[1].qid, Some(2003));
    assert_eq!(paper.failed.len(), 1);
    assert_eq!(paper.failed[0].0, 2);
}
