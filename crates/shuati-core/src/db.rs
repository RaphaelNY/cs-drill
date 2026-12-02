use surrealdb::engine::local::{Db, Mem, SurrealKv};
use surrealdb::Surreal;

pub const NS: &str = "shuati";
pub const DB: &str = "main";

pub async fn connect(path: &str) -> surrealdb::Result<Surreal<Db>> {
    let db = Surreal::new::<SurrealKv>(path).await?;
    db.use_ns(NS).use_db(DB).await?;
    Ok(db)
}

pub async fn connect_mem() -> surrealdb::Result<Surreal<Db>> {
    let db = Surreal::new::<Mem>(()).await?;
    db.use_ns(NS).use_db(DB).await?;
    Ok(db)
}

pub async fn migrate(db: &Surreal<impl surrealdb::Connection>) -> surrealdb::Result<()> {
    db.query(MIGRATIONS).await?.check()?;
    Ok(())
}

/// v1 基线 DDL：单一真源在 `migrations/shuati/0001_baseline.surql`，编译期内嵌。
///
/// 这段 DDL 原先内联在本文件里，与 `migrations/` 下的版本化脚本各存一份。抽出为
/// 迁移文件后，这里的 [`migrate`] 与 `shuati-cli` 的迁移 runner 读的是同一份字节，
/// 不会再出现"代码里的 schema 与迁移文件里的 schema 悄悄漂移"。
const MIGRATIONS: &str = include_str!("../../../migrations/shuati/0001_baseline.surql");

#[cfg(test)]
mod tests {
    use super::*;
    use surrealdb::types::SurrealValue;

    #[derive(Debug, serde::Serialize, serde::Deserialize, SurrealValue)]
    struct Probe {
        v: i64,
    }

    /// 一条满足 v1 全部必填字段的题目；`hash` 由调用方给，用来验唯一索引。
    const SEED_QUESTION: &str = "CREATE $id CONTENT { \
        module: '数量关系', qtype: 'single', stem: '<p>1 + 1 = ?</p>', \
        options: [{ key: 'A', text: '2' }], answer: ['A'], sources: [], \
        weight: 1, tags: [], images: [], hash: $hash, dup_candidates: [] \
    }";

    #[tokio::test]
    async fn migrate_then_write_read() {
        let db = connect_mem().await.unwrap();
        migrate(&db).await.unwrap();
        // 再跑一遍验证幂等：全部 IF NOT EXISTS，不报错
        migrate(&db).await.unwrap();

        let created: Option<Probe> = db
            .query("CREATE meta:probe CONTENT { v: 1 }")
            .await
            .unwrap()
            .take(0)
            .unwrap();
        assert!(created.is_some());
        let got: Option<Probe> = db.select(("meta", "probe")).await.unwrap();
        assert_eq!(got.unwrap().v, 1);
    }

    /// 幂等不能只靠"第二遍没报错"证明：重复执行后 schema 仍生效。
    /// 写入一条题 → 第三遍 migrate → hash 唯一索引照样挡住重复写入。
    #[tokio::test]
    async fn migrate_twice_keeps_schema_enforced() {
        let db = connect_mem().await.unwrap();
        migrate(&db).await.unwrap();
        migrate(&db).await.unwrap();

        db.query(SEED_QUESTION)
            .bind(("id", surrealdb::types::RecordId::new("question", "seed_a")))
            .bind(("hash", "probe-hash-1".to_string()))
            .await
            .unwrap()
            .check()
            .unwrap();

        migrate(&db).await.unwrap();

        // 不同 record id、同一个 hash：只有唯一索引还在才报错
        let dup = db
            .query(SEED_QUESTION)
            .bind(("id", surrealdb::types::RecordId::new("question", "seed_b")))
            .bind(("hash", "probe-hash-1".to_string()))
            .await
            .unwrap()
            .check();
        assert!(
            dup.is_err(),
            "重复 hash 应被 idx_question_hash 拒绝：{dup:?}"
        );
    }
}
