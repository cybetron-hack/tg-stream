use std::env;

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub port: u16,
    pub public_base_url: String,
    pub data_dir: String,
    pub database_url: Option<String>,
    pub telegram_api_id: Option<String>,
    pub telegram_api_hash: Option<String>,
    pub telegram_bot_token: Option<String>,
    pub allowed_chat_ids: Vec<i64>,
    pub multi_bot_tokens: Vec<String>,
    pub tmdb_api_key: Option<String>,
    pub ops_key: Option<String>,
    pub webhook_secret: Option<String>,
}

fn first_env(keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Ok(v) = env::var(k) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

impl AppConfig {
    /// Loads environment variables matching apex/tg_streamer.py 1:1.
    pub fn from_env() -> Self {
        let port = first_env(&["PORT", "TG_LISTEN_PORT"])
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(8080);

        let public_base_url = first_env(&["PUBLIC_BASE_URL", "PUBLIC_URL"])
            .unwrap_or_else(|| "https://jishnupg-filetolink.hf.space".to_string())
            .trim_end_matches('/')
            .to_string();

        let data_dir = first_env(&["APEX_DATA_DIR"]).unwrap_or_else(|| "/data/jellyfin".to_string());

        let allowed_chat_ids = first_env(&["TELEGRAM_ALLOWED_CHAT_IDS", "TG_CHANNEL_ID"])
            .map(|raw| {
                raw.split(',')
                    .filter_map(|s| s.trim().parse::<i64>().ok())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        // Discover JELLYFIN_MULTI_TOKEN1, JELLYFIN_MULTI_TOKEN2, ...
        let mut multi_bot_tokens = Vec::new();
        for idx in 1..=32 {
            let key = format!("JELLYFIN_MULTI_TOKEN{idx}");
            if let Ok(tok) = env::var(&key) {
                let t = tok.trim();
                if !t.is_empty() {
                    multi_bot_tokens.push(t.to_string());
                }
            }
        }

        Self {
            port,
            public_base_url,
            data_dir,
            database_url: first_env(&["DATABASE_URL"]),
            telegram_api_id: first_env(&["JELLYFIN_API_ID", "TELEGRAM_API_ID", "TG_API_ID", "API_ID"]),
            telegram_api_hash: first_env(&["JELLYFIN_API_HASH", "TELEGRAM_API_HASH", "TG_API_HASH", "API_HASH"]),
            telegram_bot_token: first_env(&["TELEGRAM_BOT_TOKEN", "TG_BOT_TOKEN", "BOT_TOKEN"]),
            allowed_chat_ids,
            multi_bot_tokens,
            tmdb_api_key: first_env(&["TMDB_API_KEY"]),
            ops_key: first_env(&["APEX_OPS_KEY", "APEX_SECRET_KEY", "TG_REVIEW_ADMIN_KEY", "HF_TOKEN"]),
            webhook_secret: first_env(&["APEX_WEBHOOK_SECRET"]),
        }
    }
}
