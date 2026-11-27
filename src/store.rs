use moka::future::Cache;
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
};
use std::{str::FromStr, time::Duration};

#[derive(Clone)]
pub struct LinkStore {
    pool: SqlitePool,
    cache: Cache<String, String>,
}

impl LinkStore {
    pub async fn open() -> Result<Self, Box<dyn std::error::Error>> {
        let database_url =
            std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite://links.db".into());
        let options = SqliteConnectOptions::from_str(&database_url)?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await?;
        sqlx::migrate!().run(&pool).await?;

        Ok(Self {
            pool,
            cache: Cache::new(10_000),
        })
    }

    pub async fn insert(&self, code: &str, target: &str) -> Result<bool, sqlx::Error> {
        let result = sqlx::query!(
            "INSERT INTO links (code, target_url) VALUES (?, ?) ON CONFLICT(code) DO NOTHING",
            code,
            target,
        )
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Ok(false);
        }
        // 写入已提交。即使缓存随后被清空，请求也可以从数据库读取。
        self.cache.insert(code.to_owned(), target.to_owned()).await;
        Ok(true)
    }

    pub async fn get(&self, code: &str) -> Result<Option<String>, sqlx::Error> {
        if let Some(target) = self.cache.get(code).await {
            return Ok(Some(target));
        }

        let target = sqlx::query_scalar!("SELECT target_url FROM links WHERE code = ?", code)
            .fetch_optional(&self.pool)
            .await?;
        if let Some(target) = &target {
            self.cache.insert(code.to_owned(), target.clone()).await;
        }
        Ok(target)
    }
}
