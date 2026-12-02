use anyhow::{Context, Result};
use clap::Parser;
use importer::parser::parse_paper;
use importer::report::{render_markdown, ReportData};
use importer::store::import_paper;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[derive(Parser)]
#[command(name = "importer", about = "xingcezhenti 题库导入工具")]
struct Args {
    /// 题库根目录（xingcezhenti 仓库路径）
    #[arg(long)]
    data: PathBuf,
    /// SurrealDB 数据库路径
    #[arg(long)]
    db: String,
    /// 报告输出路径
    #[arg(long, default_value = "import-report.md")]
    report: PathBuf,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    let db = shuati_core::db::connect(&args.db)
        .await
        .with_context(|| format!("连接数据库失败: {}", args.db))?;
    shuati_core::db::migrate(&db).await?;

    let mut report = ReportData::default();

    let mut md_files: Vec<PathBuf> = WalkDir::new(&args.data)
        .into_iter()
        .filter_map(|e| e.ok())
        .map(|e| e.into_path())
        .filter(|p| {
            p.extension().is_some_and(|ext| ext == "md")
                && !p
                    .file_name()
                    .is_some_and(|n| n == "README.md" || n.to_string_lossy().starts_with("蒸馏"))
        })
        .collect();
    md_files.sort();

    for (i, path) in md_files.iter().enumerate() {
        let content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) => {
                report.papers_total += 1;
                report.papers_failed += 1;
                report
                    .failures
                    .push((path.display().to_string(), format!("读取失败: {e}")));
                continue;
            }
        };
        report.papers_total += 1;
        match parse_paper(&content) {
            Ok(paper) => {
                for (seq, err) in &paper.failed {
                    report.failures.push((
                        path.display().to_string(),
                        format!("第 {seq} 题: {err}"),
                    ));
                }
                match import_paper(&db, &paper).await {
                    Ok(stats) => {
                        report.questions_created += stats.created;
                        report.questions_merged += stats.merged;
                        report.dup_flagged += stats.dup_flagged;
                    }
                    Err(e) => {
                        report.papers_failed += 1;
                        report
                            .failures
                            .push((path.display().to_string(), format!("入库失败: {e}")));
                    }
                }
            }
            Err(e) => {
                report.papers_failed += 1;
                report
                    .failures
                    .push((path.display().to_string(), e.to_string()));
            }
        }
        if (i + 1) % 50 == 0 {
            eprintln!(
                "进度 {}/{} 卷（新建 {} / 合并 {}）",
                i + 1,
                md_files.len(),
                report.questions_created,
                report.questions_merged
            );
        }
    }

    // 图片复制到 <db 同级>/images/
    let images_src = args.data.join("90-图片");
    if images_src.is_dir() {
        let db_path = Path::new(&args.db);
        let images_dst = db_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("images");
        copy_dir(&images_src, &images_dst).context("复制图片目录失败")?;
        report.images_copied = true;
        eprintln!("图片已复制到 {}", images_dst.display());
    } else {
        eprintln!(
            "⚠️  警告：未找到图片目录 {}，含图题目将无法渲染！",
            images_src.display()
        );
    }

    // 疑似重复对从库里捞出来写进报告
    let dup_rows: Vec<serde_json::Value> = db
        .query("SELECT id, dup_candidates FROM question WHERE array::len(dup_candidates) > 0")
        .await?
        .take(0)?;
    report.dup_pairs = dup_rows
        .into_iter()
        .map(|row| {
            let id = row["id"].to_string();
            let dups = row["dup_candidates"]
                .as_array()
                .map(|a| a.iter().map(|v| v.to_string()).collect())
                .unwrap_or_default();
            (id, dups)
        })
        .collect();

    std::fs::write(&args.report, render_markdown(&report))?;
    eprintln!(
        "完成：{} 卷 / 新建 {} 题 / 合并 {} / 疑似重复 {} / 失败 {}，报告见 {}",
        report.papers_total,
        report.questions_created,
        report.questions_merged,
        report.dup_flagged,
        report.papers_failed,
        args.report.display()
    );
    Ok(())
}

fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    for entry in WalkDir::new(src).into_iter().filter_map(|e| e.ok()) {
        let rel = entry.path().strip_prefix(src)?.to_path_buf();
        let target = dst.join(&rel);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target)?;
        } else {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}
