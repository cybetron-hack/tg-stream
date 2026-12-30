use crate::db::{ReviewEntry, WatchProgress};
use crate::models::CatalogItem;
use argon2::{
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use rand_core::{OsRng, RngCore};
use sqlx::{postgres::PgPoolOptions, PgPool, Row};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// Argon2id password hash with a per-user random CSPRNG salt.
pub fn hash_password(password: &str) -> String {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .expect("argon2 hash failed")
        .to_string()
}

/// Legacy deterministic hash kept only for one-time transparent upgrade on login.
fn legacy_hash_password(email: &str, password: &str) -> String {
    let salt = "appletv_clone_v1_salt";
    let mut h1 = DefaultHasher::new();
    format!("{salt}:{}:{}", email.trim().to_ascii_lowercase(), password).hash(&mut h1);
    let mut h2 = DefaultHasher::new();
    format!("{password}:{salt}:{}", email.trim().to_ascii_lowercase()).hash(&mut h2);
    format!("{:016x}{:016x}", h1.finish(), h2.finish())
}

fn generate_session_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let mut out = String::with_capacity(4 + 64);
    out.push_str("atv_");
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Supabase / Postgres persistent catalog backing apex-tg-rust on Render.
#[derive(Clone)]
pub struct PgCatalog {
    pool: PgPool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UserSummary {
    pub email: String,
    pub display_name: String,
    pub role: String,
    pub is_active: bool,
    pub expires_at: Option<i64>,
    pub last_login_at: Option<i64>,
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
        let this = Self { pool };
        let _ = this.init_users_table().await;
        Ok(this)
    }

    /// Creates the `users` and `user_watch_progress` tables and seeds the default account.
    pub async fn init_users_table(&self) -> Result<(), sqlx::Error> {
        let _ = sqlx::query(
            "CREATE TABLE IF NOT EXISTS user_watch_progress (
               user_email TEXT NOT NULL,
               item_id TEXT NOT NULL,
               episode_number INT NOT NULL DEFAULT 0,
               progress DOUBLE PRECISION NOT NULL DEFAULT 0,
               position_ms BIGINT NOT NULL DEFAULT 0,
               duration_ms BIGINT NOT NULL DEFAULT 0,
               updated_at BIGINT NOT NULL,
               PRIMARY KEY (user_email, item_id, episode_number)
             )",
        )
        .execute(&self.pool)
        .await;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS users (
               email TEXT PRIMARY KEY,
               password_hash TEXT NOT NULL,
               display_name TEXT NOT NULL DEFAULT 'Jishnu P G',
               profile_image_url TEXT,
               auth_token TEXT,
               created_at BIGINT NOT NULL,
               updated_at BIGINT NOT NULL
             )",
        )
        .execute(&self.pool)
        .await?;
        let _ = sqlx::query("ALTER TABLE users ADD COLUMN IF NOT EXISTS profile_image_url TEXT")
            .execute(&self.pool)
            .await;
        let _ = sqlx::query("ALTER TABLE users ADD COLUMN IF NOT EXISTS approval_status TEXT NOT NULL DEFAULT 'approved'")
            .execute(&self.pool)
            .await;
        let _ = sqlx::query("ALTER TABLE users ADD COLUMN IF NOT EXISTS is_active BOOLEAN NOT NULL DEFAULT TRUE")
            .execute(&self.pool)
            .await;
        let _ = sqlx::query("ALTER TABLE users ADD COLUMN IF NOT EXISTS role TEXT NOT NULL DEFAULT 'user'")
            .execute(&self.pool)
            .await;
        let _ = sqlx::query("ALTER TABLE users ADD COLUMN IF NOT EXISTS fcm_token TEXT")
            .execute(&self.pool)
            .await;
        let _ = sqlx::query("ALTER TABLE users ADD COLUMN IF NOT EXISTS expires_at BIGINT")
            .execute(&self.pool)
            .await;
        let _ = sqlx::query("ALTER TABLE users ADD COLUMN IF NOT EXISTS last_login_at BIGINT")
            .execute(&self.pool)
            .await;

        if let (Ok(admin_email), Ok(admin_pass)) = (
            std::env::var("ADMIN_EMAIL"),
            std::env::var("ADMIN_PASSWORD"),
        ) {
            let norm_email = admin_email.trim().to_ascii_lowercase();
            if !norm_email.is_empty() && !admin_pass.is_empty() {
                let seed_hash = crate::pg::hash_password(&admin_pass);
                let default_avatar =
                    "https://tg-stream-ml2y.onrender.com/tg-stream/auth/avatar/jishnu.png";
                sqlx::query(
                    "INSERT INTO users (email, password_hash, display_name, profile_image_url, created_at, updated_at)
                     VALUES ($1, $2, 'Jishnu P G', $3, EXTRACT(EPOCH FROM NOW())::BIGINT, EXTRACT(EPOCH FROM NOW())::BIGINT)
                     ON CONFLICT(email) DO UPDATE SET
                       display_name = 'Jishnu P G',
                       profile_image_url = COALESCE(users.profile_image_url, EXCLUDED.profile_image_url)",
                )
                .bind(&norm_email)
                .bind(seed_hash)
                .bind(default_avatar)
                .execute(&self.pool)
                .await?;
            }
        }
        Ok(())
    }

    /// Verifies email + password against Supabase `users` using Argon2id (with transparent
    /// upgrade for legacy hashes), issuing a fresh CSPRNG session token on success.
    pub async fn verify_login(
        &self,
        email: &str,
        password: &str,
    ) -> Option<(String, Option<String>, String)> {
        let norm_email = email.trim().to_ascii_lowercase();
        let row = sqlx::query(
            "SELECT password_hash, display_name, profile_image_url, is_active, expires_at
             FROM users WHERE LOWER(email) = $1",
        )
        .bind(&norm_email)
        .fetch_optional(&self.pool)
        .await
        .ok()??;
        let is_active: bool = row.try_get("is_active").unwrap_or(true);
        if !is_active {
            return None;
        }
        let expires_at: Option<i64> = row.try_get("expires_at").ok().flatten();
        if let Some(exp) = expires_at {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            if now >= exp {
                return None;
            }
        }
        let stored_hash: String = row.try_get("password_hash").ok()?;
        let mut needs_rehash = false;
        let valid = if stored_hash.starts_with("$argon2") {
            PasswordHash::new(&stored_hash)
                .ok()
                .map(|parsed| Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok())
                .unwrap_or(false)
        } else {
            let legacy = legacy_hash_password(&norm_email, password);
            if stored_hash == legacy {
                needs_rehash = true;
                true
            } else {
                false
            }
        };
        if !valid {
            return None;
        }
        if needs_rehash {
            let new_hash = hash_password(password);
            let _ = sqlx::query(
                "UPDATE users SET password_hash = $1, updated_at = EXTRACT(EPOCH FROM NOW())::BIGINT WHERE LOWER(email) = $2",
            )
            .bind(&new_hash)
            .bind(&norm_email)
            .execute(&self.pool)
            .await;
        }
        let display_name: String = row
            .try_get("display_name")
            .unwrap_or_else(|_| "Jishnu P G".to_string());
        let profile_image_url: Option<String> = row.try_get("profile_image_url").ok().flatten();
        let token = generate_session_token();
        let _ = sqlx::query(
            "UPDATE users
             SET auth_token = $1,
                 last_login_at = EXTRACT(EPOCH FROM NOW())::BIGINT,
                 updated_at = EXTRACT(EPOCH FROM NOW())::BIGINT
             WHERE LOWER(email) = $2",
        )
        .bind(&token)
        .bind(&norm_email)
        .execute(&self.pool)
        .await;
        Some((display_name, profile_image_url, token))
    }

    /// Verifies a session token is active and not expired; returns (email, role).
    pub async fn verify_token(&self, token: &str) -> Option<(String, String)> {
        let tok = token.trim();
        if tok.is_empty() {
            return None;
        }
        let row = sqlx::query(
            "SELECT email, role, is_active, expires_at FROM users WHERE auth_token = $1",
        )
        .bind(tok)
        .fetch_optional(&self.pool)
        .await
        .ok()??;
        if !row.try_get::<bool, _>("is_active").unwrap_or(false) {
            return None;
        }
        let expires_at: Option<i64> = row.try_get("expires_at").ok().flatten();
        if let Some(exp) = expires_at {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            if now >= exp {
                return None;
            }
        }
        let email: String = row.try_get("email").ok()?;
        let role: String = row.try_get("role").unwrap_or_else(|_| "user".to_string());
        Some((email, role))
    }

    pub async fn create_user(
        &self,
        email: &str,
        password: &str,
        display_name: &str,
        role: &str,
    ) -> Result<(), sqlx::Error> {
        let norm_email = email.trim().to_ascii_lowercase();
        let hash = hash_password(password);
        sqlx::query(
            "INSERT INTO users (email, password_hash, display_name, role, is_active, created_at, updated_at)
             VALUES ($1, $2, $3, $4, TRUE, EXTRACT(EPOCH FROM NOW())::BIGINT, EXTRACT(EPOCH FROM NOW())::BIGINT)
             ON CONFLICT(email) DO UPDATE SET
               password_hash = EXCLUDED.password_hash,
               display_name = EXCLUDED.display_name,
               role = EXCLUDED.role,
               is_active = TRUE,
               auth_token = NULL,
               updated_at = EXTRACT(EPOCH FROM NOW())::BIGINT",
        )
        .bind(&norm_email)
        .bind(&hash)
        .bind(display_name.trim())
        .bind(role)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Insert-only user registration as pending; returns Ok(false) if the email already exists.
    pub async fn register_user(
        &self,
        email: &str,
        password: &str,
        display_name: &str,
    ) -> Result<bool, sqlx::Error> {
        let norm_email = email.trim().to_ascii_lowercase();
        let hash = hash_password(password);
        let res = sqlx::query(
            "INSERT INTO users (email, password_hash, display_name, role, is_active, approval_status, created_at, updated_at)
             VALUES ($1, $2, $3, 'user', FALSE, 'pending', EXTRACT(EPOCH FROM NOW())::BIGINT, EXTRACT(EPOCH FROM NOW())::BIGINT)
             ON CONFLICT(email) DO NOTHING",
        )
        .bind(&norm_email)
        .bind(&hash)
        .bind(display_name.trim())
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn set_approval_status(&self, email: &str, approved: bool) -> Result<u64, sqlx::Error> {
        let norm_email = email.trim().to_ascii_lowercase();
        let res = if approved {
            sqlx::query(
                "UPDATE users SET is_active = TRUE, approval_status = 'approved', updated_at = EXTRACT(EPOCH FROM NOW())::BIGINT WHERE email = $1",
            )
            .bind(&norm_email)
            .execute(&self.pool)
            .await?
        } else {
            sqlx::query(
                "UPDATE users SET is_active = FALSE, approval_status = 'rejected', auth_token = NULL, updated_at = EXTRACT(EPOCH FROM NOW())::BIGINT WHERE email = $1",
            )
            .bind(&norm_email)
            .execute(&self.pool)
            .await?
        };
        Ok(res.rows_affected())
    }

    pub async fn get_approval_status(&self, email: &str) -> Option<String> {
        let norm_email = email.trim().to_ascii_lowercase();
        let row = sqlx::query("SELECT approval_status FROM users WHERE email = $1")
            .bind(&norm_email)
            .fetch_optional(&self.pool)
            .await
            .ok()??;
        row.try_get("approval_status").ok()
    }

    pub async fn set_fcm_token(&self, email: &str, token: &str) -> Result<(), sqlx::Error> {
        let norm_email = email.trim().to_ascii_lowercase();
        sqlx::query("UPDATE users SET fcm_token = $2, updated_at = EXTRACT(EPOCH FROM NOW())::BIGINT WHERE email = $1")
            .bind(&norm_email)
            .bind(token.trim())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn get_fcm_token(&self, email: &str) -> Option<String> {
        let norm_email = email.trim().to_ascii_lowercase();
        let row = sqlx::query("SELECT fcm_token FROM users WHERE email = $1")
            .bind(&norm_email)
            .fetch_optional(&self.pool)
            .await
            .ok()??;
        row.try_get::<Option<String>, _>("fcm_token").ok().flatten().filter(|s| !s.trim().is_empty())
    }

    pub async fn set_user_active(&self, email: &str, active: bool) -> Result<u64, sqlx::Error> {
        let norm_email = email.trim().to_ascii_lowercase();
        let res = if active {
            sqlx::query(
                "UPDATE users SET is_active = TRUE, updated_at = EXTRACT(EPOCH FROM NOW())::BIGINT WHERE LOWER(email) = $1",
            )
            .bind(&norm_email)
            .execute(&self.pool)
            .await?
        } else {
            sqlx::query(
                "UPDATE users SET is_active = FALSE, auth_token = NULL, updated_at = EXTRACT(EPOCH FROM NOW())::BIGINT WHERE LOWER(email) = $1",
            )
            .bind(&norm_email)
            .execute(&self.pool)
            .await?
        };
        Ok(res.rows_affected())
    }

    pub async fn kick_user(&self, email: &str) -> Result<u64, sqlx::Error> {
        let norm_email = email.trim().to_ascii_lowercase();
        let res = sqlx::query(
            "UPDATE users SET auth_token = NULL, updated_at = EXTRACT(EPOCH FROM NOW())::BIGINT WHERE LOWER(email) = $1",
        )
        .bind(&norm_email)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected())
    }

    pub async fn reset_user_password(&self, email: &str, new_password: &str) -> Result<u64, sqlx::Error> {
        let norm_email = email.trim().to_ascii_lowercase();
        let hash = hash_password(new_password);
        let res = sqlx::query(
            "UPDATE users SET password_hash = $1, auth_token = NULL, updated_at = EXTRACT(EPOCH FROM NOW())::BIGINT WHERE LOWER(email) = $2",
        )
        .bind(&hash)
        .bind(&norm_email)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected())
    }

    pub async fn set_user_expiry(&self, email: &str, expires_at: Option<i64>) -> Result<u64, sqlx::Error> {
        let norm_email = email.trim().to_ascii_lowercase();
        let res = sqlx::query(
            "UPDATE users SET expires_at = $1, updated_at = EXTRACT(EPOCH FROM NOW())::BIGINT WHERE LOWER(email) = $2",
        )
        .bind(expires_at)
        .bind(&norm_email)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected())
    }

    pub async fn list_users(&self) -> Vec<UserSummary> {
        let Ok(rows) = sqlx::query(
            "SELECT email, display_name, role, is_active, expires_at, last_login_at
             FROM users ORDER BY created_at DESC",
        )
        .fetch_all(&self.pool)
        .await
        else {
            return Vec::new();
        };
        rows.into_iter()
            .filter_map(|r| {
                Some(UserSummary {
                    email: r.try_get("email").ok()?,
                    display_name: r.try_get("display_name").unwrap_or_default(),
                    role: r.try_get("role").unwrap_or_else(|_| "user".to_string()),
                    is_active: r.try_get("is_active").unwrap_or(true),
                    expires_at: r.try_get("expires_at").ok().flatten(),
                    last_login_at: r.try_get("last_login_at").ok().flatten(),
                })
            })
            .collect()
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

    pub async fn save_progress_for_user(
        &self,
        user_email: &str,
        p: &WatchProgress,
    ) -> Result<(), sqlx::Error> {
        let norm_email = user_email.trim().to_ascii_lowercase();
        sqlx::query(
            "INSERT INTO user_watch_progress (user_email, item_id, episode_number, progress, position_ms, duration_ms, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, EXTRACT(EPOCH FROM NOW())::BIGINT)
             ON CONFLICT(user_email, item_id, episode_number) DO UPDATE SET
               progress = EXCLUDED.progress,
               position_ms = EXCLUDED.position_ms,
               duration_ms = EXCLUDED.duration_ms,
               updated_at = EXCLUDED.updated_at",
        )
        .bind(&norm_email)
        .bind(&p.item_id)
        .bind(p.episode_number as i32)
        .bind(p.progress)
        .bind(p.position_ms)
        .bind(p.duration_ms)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_progress_for_user(&self, user_email: &str) -> Vec<WatchProgress> {
        let norm_email = user_email.trim().to_ascii_lowercase();
        let Ok(rows) = sqlx::query(
            "SELECT item_id, episode_number, progress, position_ms, duration_ms, updated_at
             FROM user_watch_progress
             WHERE user_email = $1
             ORDER BY updated_at DESC",
        )
        .bind(&norm_email)
        .fetch_all(&self.pool)
        .await
        else {
            return Vec::new();
        };
        rows.into_iter()
            .filter_map(|r| {
                Some(WatchProgress {
                    item_id: r.try_get("item_id").ok()?,
                    episode_number: r.try_get::<i32, _>("episode_number").ok()?.max(0) as u32,
                    progress: r.try_get("progress").ok()?,
                    position_ms: r.try_get("position_ms").ok()?,
                    duration_ms: r.try_get("duration_ms").ok()?,
                    updated_at: r.try_get("updated_at").ok()?,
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
