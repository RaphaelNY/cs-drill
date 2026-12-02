//! M1 验收核对：对导入后的数据库做只读抽查。
//! 用法：cargo run -p importer --release --example verify -- <db路径>

use shuati_core::model::Question;

#[tokio::main]
async fn main() -> surrealdb::Result<()> {
    let db_path = std::env::args().nth(1).unwrap_or_else(|| "data/shuati.db".into());
    let db = shuati_core::db::connect(&db_path).await?;
    db.use_ns("shuati").use_db("main").await?;

    let total: Vec<serde_json::Value> = db
        .query("SELECT count() FROM question GROUP ALL")
        .await?
        .take(0)?;
    println!("题目总数: {:?}", total.first().map(|v| &v["count"]));

    let weighted: Vec<serde_json::Value> = db
        .query("SELECT count() FROM question WHERE weight > 1 GROUP ALL")
        .await?
        .take(0)?;
    println!("weight>1（跨卷合并）题数: {:?}", weighted.first().map(|v| &v["count"]));

    // 字段完整性全量统计
    let bad: Vec<serde_json::Value> = db
        .query(
            "SELECT count() FROM question WHERE stem = '' OR array::len(options) = 0 OR array::len(answer) = 0 OR explanation = NONE GROUP ALL",
        )
        .await?
        .take(0)?;
    println!(
        "字段缺失题数(stem空/无选项/无答案/无解析): {:?}",
        bad.first().map(|v| &v["count"])
    );
    for (label, cond) in [
        ("stem空", "stem = ''"),
        ("无选项", "array::len(options) = 0"),
        ("无答案", "array::len(answer) = 0"),
        ("无解析", "explanation = NONE"),
    ] {
        let n: Vec<serde_json::Value> = db
            .query(format!("SELECT count() FROM question WHERE {cond} GROUP ALL"))
            .await?
            .take(0)?;
        println!("  {label}: {:?}", n.first().map(|v| &v["count"]));
    }

    // 无选项题抽样（判断题排查）
    let no_opts: Vec<Question> = db
        .query("SELECT * FROM question WHERE array::len(options) = 0 LIMIT 3")
        .await?
        .take(0)?;
    for q in &no_opts {
        println!(
            "无选项题: qtype={} answer={:?} 题干={:.60} 来源={:?}",
            q.qtype,
            q.answer,
            q.stem,
            q.sources.first().map(|s| s.paper.clone())
        );
    }

    // 资料分析材料抽查：stem 中应包含材料分隔符
    let zl: Vec<Question> = db
        .query("SELECT * FROM question WHERE module = '资料分析' LIMIT 5")
        .await?
        .take(0)?;
    for q in &zl {
        let has_material = q.stem.contains("\n\n---\n\n");
        println!(
            "资料分析题 {}: 材料并入={} 选项数={} 答案={:?}",
            q.id.as_ref().map(|i| format!("{i:?}")).unwrap_or_default(),
            has_material,
            q.options.len(),
            q.answer
        );
    }

    // 图片链路：抽 20 道含图题，确认引用的图片文件存在于 <db目录>/images/
    let with_images: Vec<Question> = db
        .query("SELECT * FROM question WHERE array::len(images) > 0 LIMIT 20")
        .await?
        .take(0)?;
    let images_root = std::path::Path::new(&db_path)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("images");
    let mut missing = 0;
    for q in &with_images {
        for img in &q.images {
            // img 形如 "images/公式图/x.png"，是相对于 images 根目录上一级（app data 目录）的路径
            let rel = img.strip_prefix("images/").unwrap_or(img);
            if !images_root.join(rel).is_file() {
                missing += 1;
                println!("  缺图: {} (题 {:?})", img, q.id);
            }
        }
    }
    println!(
        "图片链路: 抽查 {} 道含图题，缺失文件数={}（images 根目录 {}）",
        with_images.len(),
        missing,
        images_root.display()
    );

    // 随机抽 5 题看字段
    let sample: Vec<Question> = db
        .query("SELECT * FROM question WHERE weight > 1 LIMIT 5")
        .await?
        .take(0)?;
    for q in &sample {
        println!(
            "高频题 weight={} sources={} 模块={} 题干前20字={:.20}",
            q.weight,
            q.sources.len(),
            q.module,
            q.stem
        );
    }
    Ok(())
}
