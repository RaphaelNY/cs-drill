use crate::parser::ParsedPaper;
use crate::similar::{jaccard_sets, ngram_set};
use anyhow::Result;
use shuati_core::model::{Question, Source};
use shuati_core::normalize::{content_hash, normalize_text};
use std::collections::HashSet;
use surrealdb::engine::local::Db;
use surrealdb::types::RecordId;
use surrealdb::Surreal;

const DUP_THRESHOLD: f64 = 0.85;
const NGRAM_N: usize = 3;

#[derive(Debug, Default)]
pub struct ImportStats {
    pub created: usize,
    pub merged: usize,
    pub dup_flagged: usize,
}

pub async fn import_paper(db: &Surreal<Db>, paper: &ParsedPaper) -> Result<ImportStats> {
    let mut stats = ImportStats::default();

    // 疑似重复检测的内存缓存：(记录 id, 归一化题干的 n-gram 集合, 材料标识)，同模块一次读入、随导入追加
    let mut cache: Vec<(RecordId, HashSet<String>, Option<i64>)> = {
        let rows: Vec<Question> = db
            .query("SELECT * FROM question WHERE module = $m")
            .bind(("m", paper.module.clone()))
            .await?
            .take(0)?;
        rows.into_iter()
            .filter_map(|q| {
                q.id.map(|id| {
                    (
                        id,
                        ngram_set(&normalize_text(&q.stem), NGRAM_N),
                        q.material_id,
                    )
                })
            })
            .collect()
    };

    for q in &paper.questions {
        let hash = content_hash(&q.stem, &q.options, &q.answer);
        let found: Option<Question> = db
            .query("SELECT * FROM question WHERE hash = $hash")
            .bind(("hash", hash.clone()))
            .await?
            .take(0)?;

        let source = Source {
            year: paper.year,
            region: paper.region.clone(),
            paper: paper.title.clone(),
            seq: q.seq,
        };

        if let Some(mut existing) = found {
            if !existing
                .sources
                .iter()
                .any(|s| s.paper == source.paper && s.seq == source.seq)
            {
                existing.sources.push(source);
            }
            existing.weight = existing.sources.len() as i64;
            // 老库里的记录可能还没回填「含图」标签，合并时顺手补齐（幂等）
            let has_images = existing.has_images();
            shuati_core::model::ensure_image_tag(&mut existing.tags, has_images);
            let id = existing.id.clone().expect("已存在的题目必有 id");
            let _: Option<Question> = db.update(id).content(existing).await?;
            stats.merged += 1;
            continue;
        }

        // 未命中：疑似重复检测（不自动合并，互标 dup_candidates）
        // 同材料兄弟题（资料分析/篇章阅读共用材料的小题）彼此题干高度相似但非重复，排除
        let norm_stem = normalize_text(&q.stem);
        let stem_grams = ngram_set(&norm_stem, NGRAM_N);
        let dup_ids: Vec<RecordId> = cache
            .iter()
            .filter(|(_, grams, mid)| {
                !(q.material_id.is_some() && *mid == q.material_id)
                    && jaccard_sets(&stem_grams, grams) >= DUP_THRESHOLD
            })
            .map(|(id, _, _)| id.clone())
            .collect();

        // 判断题：源数据无选项行、答案为 A/B（A=正确 B=错误），合成选项
        let is_judge = q.options.is_empty()
            && !q.answer.is_empty()
            && q.answer.iter().all(|a| a == "A" || a == "B");
        let options = if is_judge {
            vec![
                shuati_core::model::QuestionOption {
                    key: "A".into(),
                    text: "正确".into(),
                },
                shuati_core::model::QuestionOption {
                    key: "B".into(),
                    text: "错误".into(),
                },
            ]
        } else {
            q.options.clone()
        };
        let qtype = if is_judge {
            "judge"
        } else if q.answer.len() > 1 {
            "multiple"
        } else {
            "single"
        };

        let mut tags: Vec<String> = q.tag.clone().into_iter().collect();
        // 含图题打标：终端渲染不了图，靠这个标签在刷题时跳过
        shuati_core::model::ensure_image_tag(&mut tags, !q.images.is_empty());

        let new_q = Question {
            id: None,
            module: paper.module.clone(),
            qtype: qtype.into(),
            stem: q.stem.clone(),
            options,
            answer: q.answer.clone(),
            explanation: q.explanation.clone(),
            sources: vec![source],
            weight: 1,
            tags,
            images: q.images.clone(),
            hash,
            dup_candidates: dup_ids.clone(),
            qid: q.qid,
            material_id: q.material_id,
        };
        let created: Option<Question> = db.create("question").content(new_q).await?;
        let new_id = created.and_then(|c| c.id).expect("新建题目应返回 id");

        if !dup_ids.is_empty() {
            stats.dup_flagged += 1;
            for rid in &dup_ids {
                db.query("UPDATE $rid SET dup_candidates += [$new_id]")
                    .bind(("rid", rid.clone()))
                    .bind(("new_id", new_id.clone()))
                    .await?
                    .check()?;
            }
        }

        cache.push((new_id, stem_grams, q.material_id));
        stats.created += 1;
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{ParsedPaper, ParsedQuestion};
    use shuati_core::model::{Question, QuestionOption};

    pub(super) fn parsed_q(stem: &str, opts: Vec<(&str, &str)>, answer: Vec<&str>) -> ParsedQuestion {
        ParsedQuestion {
            seq: 1,
            qid: None,
            tag: Some("测试标签".into()),
            stem: stem.into(),
            options: opts
                .into_iter()
                .map(|(k, t)| QuestionOption {
                    key: k.into(),
                    text: t.into(),
                })
                .collect(),
            answer: answer.into_iter().map(|s| s.to_string()).collect(),
            explanation: Some("解析".into()),
            images: vec![],
            material_id: None,
        }
    }

    pub(super) fn paper(title: &str, year: i64, region: &str, questions: Vec<ParsedQuestion>) -> ParsedPaper {
        ParsedPaper {
            title: title.into(),
            year,
            region: region.into(),
            module: "常识判断".into(),
            questions,
            failed: vec![],
        }
    }

    #[tokio::test]
    async fn same_question_two_papers_merges_sources_and_weight() {
        let db = shuati_core::db::connect_mem().await.unwrap();
        shuati_core::db::migrate(&db).await.unwrap();

        let q = parsed_q("下列说法正确的是", vec![("A", "甲"), ("B", "乙")], vec!["A"]);
        let p1 = paper("2020年A省卷", 2020, "A省", vec![q.clone()]);
        let p2 = paper("2021年B省卷", 2021, "B省", vec![q]);

        let s1 = import_paper(&db, &p1).await.unwrap();
        let s2 = import_paper(&db, &p2).await.unwrap();
        assert_eq!((s1.created, s1.merged), (1, 0));
        // 第二卷同题：只合并不新建
        assert_eq!((s2.created, s2.merged), (0, 1));

        let all: Vec<Question> = db.select("question").await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].sources.len(), 2);
        assert_eq!(all[0].weight, 2);
    }

    #[tokio::test]
    async fn near_duplicate_flagged_not_merged() {
        let db = shuati_core::db::connect_mem().await.unwrap();
        shuati_core::db::migrate(&db).await.unwrap();

        // 选项不同 → hash 不同 → 新题；题干仅差 3 字 → 3-gram Jaccard ≈ 0.88 ≥ 0.85 → 标记疑似重复
        let q1 = parsed_q(
            "根据我国宪法规定，下列关于公民基本权利的说法正确的是",
            vec![("A", "甲"), ("B", "乙")],
            vec!["A"],
        );
        let q2 = parsed_q(
            "根据我国宪法规定，下列关于公民基本权利的说法正确的一项是",
            vec![("A", "丙"), ("B", "丁")],
            vec!["B"],
        );
        import_paper(&db, &paper("卷一", 2020, "A", vec![q1]))
            .await
            .unwrap();
        let stats = import_paper(&db, &paper("卷二", 2021, "B", vec![q2]))
            .await
            .unwrap();

        assert_eq!(stats.created, 1);
        assert_eq!(stats.dup_flagged, 1);
        let all: Vec<Question> = db.select("question").await.unwrap();
        assert_eq!(all.len(), 2);
        assert!(!all[0].dup_candidates.is_empty() || !all[1].dup_candidates.is_empty());
    }

    #[tokio::test]
    async fn material_siblings_not_flagged_as_duplicates() {
        let db = shuati_core::db::connect_mem().await.unwrap();
        shuati_core::db::migrate(&db).await.unwrap();

        // 同一材料下的两道小题：完整题干 90% 相同（材料主导），但它们是兄弟题而非重复题
        let material = "2014年全国棉花播种面积4219.1千公顷，比2013年减少2.9%。棉花总产量616.1万吨，比2013年减产2.2%。";
        let mut q1 = parsed_q(
            &format!("{material}\n\n---\n\n2014年全国棉花单位面积产量比上年约提高了多少？"),
            vec![("A", "5.1%"), ("B", "0.7%")],
            vec!["B"],
        );
        q1.material_id = Some(42);
        let mut q2 = parsed_q(
            &format!("{material}\n\n---\n\n2014年全国棉花单位面积产量比上年约降低了多少？"),
            vec![("A", "5.1%"), ("B", "0.7%")],
            vec!["A"],
        );
        q2.material_id = Some(42);
        q2.seq = 2;

        let stats = import_paper(&db, &paper("卷一", 2020, "A", vec![q1, q2]))
            .await
            .unwrap();

        assert_eq!(stats.created, 2);
        // 兄弟题不进入疑似重复
        assert_eq!(stats.dup_flagged, 0);
        let all: Vec<Question> = db.select("question").await.unwrap();
        assert!(all.iter().all(|q| q.dup_candidates.is_empty()));
    }
}

#[cfg(test)]
mod judge_tests {
    use super::tests::{paper, parsed_q};
    use super::import_paper;
    use shuati_core::model::Question;

    #[tokio::test]
    async fn optionless_ab_question_becomes_judge_with_synthesized_options() {
        let db = shuati_core::db::connect_mem().await.unwrap();
        shuati_core::db::migrate(&db).await.unwrap();

        // 判断题：源数据无选项行，答案 A=正确 B=错误
        let q = parsed_q("公务员执行明显违法的决定应当承担相应责任。（ ）", vec![], vec!["A"]);
        let stats = import_paper(&db, &paper("卷一", 2020, "A", vec![q]))
            .await
            .unwrap();
        assert_eq!(stats.created, 1);

        let all: Vec<Question> = db.select("question").await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].qtype, "judge");
        assert_eq!(all[0].options.len(), 2);
        assert_eq!(all[0].options[0].text, "正确");
        assert_eq!(all[0].options[1].text, "错误");
        assert_eq!(all[0].answer, vec!["A"]);
    }
}
