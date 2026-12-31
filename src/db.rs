use crate::models::CatalogItem;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchProgress {
    pub item_id: String,
    pub episode_number: u32,
    pub progress: f64,
    pub position_ms: i64,
    pub duration_ms: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewEntry {
    pub id: String,
    pub chat_id: i64,
    pub message_id: i64,
    pub raw_file_name: String,
    pub reason: String,
    pub status: String,
}

/// Thread-safe SQLite catalog mirroring apex/apex_stream/media_catalog.py.
#[derive(Clone)]
pub struct CatalogDb {
    conn: Arc<Mutex<Connection>>,
}

impl CatalogDb {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS media_items (
                id TEXT PRIMARY KEY,
                chat_id INTEGER NOT NULL,
                message_id INTEGER NOT NULL,
                title TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
            );
            CREATE TABLE IF NOT EXISTS review_queue (
                id TEXT PRIMARY KEY,
                chat_id INTEGER NOT NULL,
                message_id INTEGER NOT NULL,
                raw_file_name TEXT NOT NULL,
                reason TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'review'
            );
            CREATE TABLE IF NOT EXISTS watch_progress (
                item_id TEXT PRIMARY KEY,
                episode_number INTEGER NOT NULL DEFAULT 1,
                progress REAL NOT NULL DEFAULT 0.0,
                position_ms INTEGER NOT NULL DEFAULT 0,
                duration_ms INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
            );",
        )?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn upsert_item(&self, item: &CatalogItem) -> rusqlite::Result<()> {
        let json = serde_json::to_string(item).unwrap_or_else(|_| "{}".to_string());
        let conn = self.conn.lock().expect("db lock poisoned");
        conn.execute(
            "INSERT INTO media_items (id, chat_id, message_id, title, payload_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, strftime('%s','now'))
             ON CONFLICT(id) DO UPDATE SET
               title = excluded.title,
               payload_json = excluded.payload_json,
               updated_at = excluded.updated_at",
            params![item.id, item.chat_id, item.message_id, item.title, json],
        )?;
        Ok(())
    }

    pub fn list_items(&self) -> rusqlite::Result<Vec<CatalogItem>> {
        let conn = self.conn.lock().expect("db lock poisoned");
        let mut stmt = conn.prepare(
            "SELECT payload_json FROM media_items ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows.flatten() {
            if let Ok(item) = serde_json::from_str::<CatalogItem>(&row) {
                out.push(item);
            }
        }
        Ok(out)
    }

    pub fn count_items(&self) -> rusqlite::Result<usize> {
        let conn = self.conn.lock().expect("db lock poisoned");
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM media_items", [], |r| r.get(0))?;
        Ok(count.max(0) as usize)
    }

    #[allow(dead_code)]
    pub fn enqueue_review(&self, entry: &ReviewEntry) -> rusqlite::Result<()> {
        let conn = self.conn.lock().expect("db lock poisoned");
        conn.execute(
            "INSERT OR REPLACE INTO review_queue (id, chat_id, message_id, raw_file_name, reason, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                entry.id,
                entry.chat_id,
                entry.message_id,
                entry.raw_file_name,
                entry.reason,
                entry.status
            ],
        )?;
        Ok(())
    }

    pub fn list_review(&self) -> rusqlite::Result<Vec<ReviewEntry>> {
        let conn = self.conn.lock().expect("db lock poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, message_id, raw_file_name, reason, status FROM review_queue ORDER BY rowid DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ReviewEntry {
                id: r.get(0)?,
                chat_id: r.get(1)?,
                message_id: r.get(2)?,
                raw_file_name: r.get(3)?,
                reason: r.get(4)?,
                status: r.get(5)?,
            })
        })?;
        Ok(rows.flatten().collect())
    }

    pub fn delete_item(&self, id: &str) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute("DELETE FROM media_items WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn search_items(&self, query: &str) -> rusqlite::Result<Vec<CatalogItem>> {
        let pattern = format!("%{}%", query.trim().to_ascii_lowercase());
        let conn = self.conn.lock().expect("db lock poisoned");
        let mut stmt = conn.prepare(
            "SELECT payload_json FROM media_items
             WHERE LOWER(title) LIKE ?1 OR LOWER(payload_json) LIKE ?1
             ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map(params![pattern], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows.flatten() {
            if let Ok(item) = serde_json::from_str::<CatalogItem>(&row) {
                out.push(item);
            }
        }
        Ok(out)
    }

    pub fn save_progress(&self, p: &WatchProgress) -> rusqlite::Result<()> {
        let conn = self.conn.lock().expect("db lock poisoned");
        conn.execute(
            "INSERT INTO watch_progress (item_id, episode_number, progress, position_ms, duration_ms, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, strftime('%s','now'))
             ON CONFLICT(item_id) DO UPDATE SET
               episode_number = excluded.episode_number,
               progress = excluded.progress,
               position_ms = excluded.position_ms,
               duration_ms = excluded.duration_ms,
               updated_at = excluded.updated_at",
            params![p.item_id, p.episode_number, p.progress, p.position_ms, p.duration_ms],
        )?;
        Ok(())
    }

    pub fn list_progress(&self) -> rusqlite::Result<Vec<WatchProgress>> {
        let conn = self.conn.lock().expect("db lock poisoned");
        let mut stmt = conn.prepare(
            "SELECT item_id, episode_number, progress, position_ms, duration_ms, updated_at
             FROM watch_progress ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(WatchProgress {
                item_id: r.get(0)?,
                episode_number: r.get(1)?,
                progress: r.get(2)?,
                position_ms: r.get(3)?,
                duration_ms: r.get(4)?,
                updated_at: r.get(5)?,
            })
        })?;
        Ok(rows.flatten().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::EpisodeItem;

    #[test]
    fn upsert_deduplicates_and_lists() {
        let db = CatalogDb::open(Path::new(":memory:")).expect("open memory db");
        let item = CatalogItem {
            id: "-100123_42".to_string(),
            title: "Severance".to_string(),
            eyebrow: "TELEGRAM · IMDB · MOVIE".to_string(),
            genre: "Movie".to_string(),
            year: "2025".to_string(),
            rating: "IMDb".to_string(),
            overview: String::new(),
            runtime: None,
            cast: vec![],
            language: None,
            imdb_id: Some("tt11280740".to_string()),
            tmdb_id: None,
            poster_url: None,
            backdrop_url: None,
            provider_name: None,
            provider_logo_url: None,
            chat_id: -100123,
            message_id: 42,
            stream_url: "https://example.com/tg-stream/stream/-100123/42/video.mp4".to_string(),
            metadata_source: "imdb".to_string(),
            episodes: vec![EpisodeItem {
                season: 1,
                number: 1,
                title: "Severance".to_string(),
                duration: "57m".to_string(),
                overview: None,
                thumbnail_url: None,
                air_date: None,
                chat_id: -100123,
                message_id: 42,
                stream_url: "https://example.com/tg-stream/stream/-100123/42/video.mp4".to_string(),
                variants: vec![],
            }],
            variants: vec![],
        };

        db.upsert_item(&item).unwrap();
        db.upsert_item(&item).unwrap();
        assert_eq!(db.count_items().unwrap(), 1);
        assert_eq!(db.list_items().unwrap()[0].title, "Severance");
    }
}
