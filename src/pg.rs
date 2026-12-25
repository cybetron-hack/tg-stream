use crate::db::{ReviewEntry, WatchProgress};
use crate::models::CatalogItem;
use sqlx::{postgres::PgPoolOptions, PgPool, Row};

/// Supabase / Postgres persistent catalog backing apex-tg-rust on Render.
#[derive(Clone)]
pub struct PgCatalog {
    pool: PgPool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MetadataOverride {
    pub item_id: String,
    pub normalized_key: Option<String>,
    pub chat_id: Option<i64>,
    pub message_id: Option<i64>,
    pub title: String,
    pub year: String,
    pub language: Option<String>,
    pub tmdb_id: Option<u64>,
    pub is_series: bool,
    pub locked: bool,
}

impl PgCatalog {
    pub async fn connect(database_url: &str) -> Result<Self, sqlx::Error> {
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .connect(database_url)
            .await?;
        Ok(Self { pool })
    }

    pub async fn upsert_item(&self, item: &CatalogItem) -> Result<(), sqlx::Error> {
        let payload = serde_json::to_value(item).unwrap_or_default();
        sqlx::query(
            "INSERT INTO media_items (id, chat_id, message_id, title, payload_json, updated_at)
             VALUES ($1, $2, $3, $4, $5, EXTRACT(EPOCH FROM NOW())::BIGINT)
             ON CONFLICT(id) DO UPDATE SET
               title = EXCLUDED.title,
               payload_json = EXCLUDED.payload_json,
               updated_at = EXCLUDED.updated_at",
        )
        .bind(&item.id)
        .bind(item.chat_id)
        .bind(item.message_id)
        .bind(&item.title)
        .bind(payload)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_items(&self) -> Vec<CatalogItem> {
        let Ok(rows) = sqlx::query(
            "SELECT payload_json FROM media_items ORDER BY updated_at DESC",
        )
        .fetch_all(&self.pool)
        .await
        else {
            return Vec::new();
        };
        rows.into_iter()
            .filter_map(|r| {
                let v: serde_json::Value = r.try_get("payload_json").ok()?;
                serde_json::from_value::<CatalogItem>(v).ok()
            })
            .collect()
    }

    pub async fn clear_items(&self) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM media_items").execute(&self.pool).await?;
        Ok(())
    }

    pub async fn delete_item(&self, id: &str) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM media_items WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn save_override(
        &self,
        item_id: &str,
        normalized_key: Option<&str>,
        chat_id: Option<i64>,
        message_id: Option<i64>,
        title: &str,
        year: &str,
        language: Option<&str>,
        tmdb_id: Option<u64>,
        is_series: bool,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS metadata_overrides (
               item_id TEXT PRIMARY KEY,
               normalized_key TEXT,
               chat_id BIGINT,
               message_id BIGINT,
               title TEXT NOT NULL,
               year TEXT NOT NULL,
               language TEXT,
               tmdb_id BIGINT,
               is_series BOOLEAN NOT NULL DEFAULT FALSE,
               locked BOOLEAN NOT NULL DEFAULT TRUE,
               updated_at BIGINT NOT NULL
             )",
        )
        .execute(&self.pool)
        .await?;
        let _ = sqlx::query("ALTER TABLE metadata_overrides ADD COLUMN IF NOT EXISTS normalized_key TEXT").execute(&self.pool).await;
        let _ = sqlx::query("ALTER TABLE metadata_overrides ADD COLUMN IF NOT EXISTS chat_id BIGINT").execute(&self.pool).await;
        let _ = sqlx::query("ALTER TABLE metadata_overrides ADD COLUMN IF NOT EXISTS message_id BIGINT").execute(&self.pool).await;
        let _ = sqlx::query("ALTER TABLE metadata_overrides ADD COLUMN IF NOT EXISTS locked BOOLEAN NOT NULL DEFAULT TRUE").execute(&self.pool).await;

        sqlx::query(
            "INSERT INTO metadata_overrides (item_id, normalized_key, chat_id, message_id, title, year, language, tmdb_id, is_series, locked, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, TRUE, EXTRACT(EPOCH FROM NOW())::BIGINT)
             ON CONFLICT(item_id) DO UPDATE SET
               normalized_key = COALESCE(EXCLUDED.normalized_key, metadata_overrides.normalized_key),
               chat_id = COALESCE(EXCLUDED.chat_id, metadata_overrides.chat_id),
               message_id = COALESCE(EXCLUDED.message_id, metadata_overrides.message_id),
               title = EXCLUDED.title,
               year = EXCLUDED.year,
               language = EXCLUDED.language,
               tmdb_id = EXCLUDED.tmdb_id,
               is_series = EXCLUDED.is_series,
               locked = TRUE,
               updated_at = EXCLUDED.updated_at",
        )
        .bind(item_id)
        .bind(normalized_key)
        .bind(chat_id)
        .bind(message_id)
        .bind(title)
        .bind(year)
        .bind(language)
        .bind(tmdb_id.map(|v| v as i64))
        .bind(is_series)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_overrides(&self) -> Vec<MetadataOverride> {
        let Ok(rows) = sqlx::query(
            "SELECT item_id, normalized_key, chat_id, message_id, title, year, language, tmdb_id, is_series, COALESCE(locked, TRUE) AS locked
             FROM metadata_overrides",
        )
        .fetch_all(&self.pool)
        .await
        else {
            return Vec::new();
        };
        rows.into_iter()
            .filter_map(|r| {
                Some(MetadataOverride {
                    item_id: r.try_get("item_id").ok()?,
                    normalized_key: r.try_get("normalized_key").ok().flatten(),
                    chat_id: r.try_get("chat_id").ok().flatten(),
                    message_id: r.try_get("message_id").ok().flatten(),
                    title: r.try_get("title").ok()?,
                    year: r.try_get("year").ok()?,
                    language: r.try_get("language").ok().flatten(),
                    tmdb_id: r.try_get::<Option<i64>, _>("tmdb_id").ok().flatten().map(|v| v as u64),
                    is_series: r.try_get("is_series").unwrap_or(false),
                    locked: r.try_get("locked").unwrap_or(true),
                })
            })
            .collect()
    }

    pub async fn count_items(&self) -> usize {
        sqlx::query("SELECT COUNT(*)::BIGINT AS c FROM media_items")
            .fetch_one(&self.pool)
            .await
            .ok()
            .and_then(|r| r.try_get::<i64, _>("c").ok())
            .unwrap_or(0)
            .max(0) as usize
    }

    pub async fn search_items(&self, query: &str) -> Vec<CatalogItem> {
        let pattern = format!("%{}%", query.trim().to_ascii_lowercase());
        let Ok(rows) = sqlx::query(
            "SELECT payload_json FROM media_items
             WHERE LOWER(title) LIKE $1 OR LOWER(payload_json::TEXT) LIKE $1
             ORDER BY updated_at DESC",
        )
        .bind(pattern)
        .fetch_all(&self.pool)
        .await
        else {
            return Vec::new();
        };
        rows.into_iter()
            .filter_map(|r| {
                let v: serde_json::Value = r.try_get("payload_json").ok()?;
                serde_json::from_value::<CatalogItem>(v).ok()
            })
            .collect()
    }

    pub async fn enqueue_review(&self, entry: &ReviewEntry) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO review_queue (id, chat_id, message_id, raw_file_name, reason, status)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT(id) DO UPDATE SET
               raw_file_name = EXCLUDED.raw_file_name,
               reason = EXCLUDED.reason,
               status = EXCLUDED.status",
        )
        .bind(&entry.id)
        .bind(entry.chat_id)
        .bind(entry.message_id)
        .bind(&entry.raw_file_name)
        .bind(&entry.reason)
        .bind(&entry.status)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_review(&self) -> Vec<ReviewEntry> {
        let Ok(rows) = sqlx::query(
            "SELECT id, chat_id, message_id, raw_file_name, reason, status FROM review_queue",
        )
        .fetch_all(&self.pool)
        .await
        else {
            return Vec::new();
        };
        rows.into_iter()
            .filter_map(|r| {
                Some(ReviewEntry {
                    id: r.try_get("id").ok()?,
                    chat_id: r.try_get("chat_id").ok()?,
                    message_id: r.try_get("message_id").ok()?,
                    raw_file_name: r.try_get("raw_file_name").ok()?,
                    reason: r.try_get("reason").ok()?,
                    status: r.try_get("status").ok()?,
                })
            })
            .collect()
    }

    pub async fn save_progress(&self, p: &WatchProgress) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO watch_progress (item_id, episode_number, progress, position_ms, duration_ms, updated_at)
             VALUES ($1, $2, $3, $4, $5, EXTRACT(EPOCH FROM NOW())::BIGINT)
             ON CONFLICT(item_id) DO UPDATE SET
               episode_number = EXCLUDED.episode_number,
               progress = EXCLUDED.progress,
               position_ms = EXCLUDED.position_ms,
               duration_ms = EXCLUDED.duration_ms,
               updated_at = EXCLUDED.updated_at",
        )
        .bind(&p.item_id)
        .bind(p.episode_number as i32)
        .bind(p.progress)
        .bind(p.position_ms)
        .bind(p.duration_ms)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_progress(&self) -> Vec<WatchProgress> {
        let Ok(rows) = sqlx::query(
            "SELECT item_id, episode_number, progress, position_ms, duration_ms, updated_at
             FROM watch_progress ORDER BY updated_at DESC",
        )
        .fetch_all(&self.pool)
        .await
        else {
            return Vec::new();
        };
        rows.into_iter()
            .filter_map(|r| {
                Some(WatchProgress {
                    item_id: r.try_get("item_id").ok()?,
                    episode_number: r.try_get::<i32, _>("episode_number").ok()?.max(1) as u32,
                    progress: r.try_get("progress").ok()?,
                    position_ms: r.try_get("position_ms").ok()?,
                    duration_ms: r.try_get("duration_ms").ok()?,
                    updated_at: r.try_get("updated_at").ok()?,
                })
            })
            .collect()
    }
}
