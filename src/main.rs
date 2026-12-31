mod cache;
mod config;
mod fcm;
mod db;
mod metadata;
mod models;
mod pg;
mod pool;
mod ranges;
mod stream;
mod subtitles;
mod upcoming;

use axum::{
    extract::{Extension, Path, Query, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};

#[derive(Clone, Debug)]
struct AuthedUser {
    email: String,
    #[allow(dead_code)]
    role: String,
}
use serde::Deserialize;
use config::AppConfig;
use db::CatalogDb;
use metadata::{parse_media_meta, resolve_imdb_then_tmdb};
use models::{CatalogItem, CatalogResponse, EpisodeItem, TelegramWebhookUpdate};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use tower_http::cors::CorsLayer;
use tracing::{info, warn};

#[derive(Clone)]
struct AppState {
    config: Arc<AppConfig>,
    http: reqwest::Client,
    db: CatalogDb,
    pg: Option<pg::PgCatalog>,
    pool: pool::BotPool,
    cache: cache::ChunkCache,
    mtproto: stream::MtprotoStreamer,
    upcoming_cache: upcoming::UpcomingCache,
    catalog_cache: Arc<tokio::sync::RwLock<Option<(std::time::Instant, Vec<CatalogItem>)>>>,
}

fn check_ops_auth(headers: &HeaderMap, expected: &Option<String>) -> bool {
    let Some(key) = expected.as_deref().filter(|k| !k.is_empty()) else {
        return false;
    };
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let target = format!("Bearer {key}");
    if auth.len() != target.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (a, b) in auth.bytes().zip(target.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_string()))
        .init();

    let cfg = Arc::new(AppConfig::from_env());
    let port = cfg.port;
    let db_path = PathBuf::from(&cfg.data_dir).join("media_catalog.sqlite");
    let db = CatalogDb::open(&db_path).unwrap_or_else(|err| {
        warn!("Could not open {:?} ({err}); falling back to ./media_catalog.sqlite", db_path);
        CatalogDb::open(std::path::Path::new("media_catalog.sqlite")).expect("sqlite open failed")
    });

    let bot_pool = pool::BotPool::new(
        cfg.telegram_bot_token.clone(),
        cfg.multi_bot_tokens.clone(),
        2,
    );
    let pg_client = match &cfg.database_url {
        Some(url) => match pg::PgCatalog::connect(url).await {
            Ok(p) => {
                info!("Connected to Supabase Postgres via DATABASE_URL");
                Some(p)
            }
            Err(err) => {
                warn!("Postgres connect failed ({err}); falling back to SQLite");
                None
            }
        },
        None => None,
    };

    let mtproto = stream::MtprotoStreamer::new(Arc::clone(&cfg));
    let upcoming_cache = upcoming::UpcomingCache::default();

    // Auto-refresh Upcoming releases & OTT network data every 6 hours in the background
    if let Some(tmdb_key) = cfg.tmdb_api_key.clone() {
        let bg_cache = upcoming_cache.clone();
    let bg_http = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
        tokio::spawn(async move {
            loop {
                let items = bg_cache.get_or_fetch(&bg_http, &tmdb_key, "IN").await;
                info!("Auto-refreshed Upcoming cache: {} items", items.len());
                tokio::time::sleep(std::time::Duration::from_secs(6 * 60 * 60)).await;
            }
        });
    }

    let state = AppState {
        config: cfg,
        http: reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new()),
        db,
        pg: pg_client,
        pool: bot_pool,
        cache: cache::ChunkCache::new(32 * 1024 * 1024), // 32 MB budget for Render 512 MB tier
        mtproto,
        upcoming_cache,
        catalog_cache: Arc::new(tokio::sync::RwLock::new(None)),
    };

    // Auto-run /tg-stream/reindex then /tg-stream/enrich 30s after startup and every 24 hours
    if state.config.tmdb_api_key.is_some() {
        let enrich_http = state.http.clone();
        let enrich_ops_key = state.config.ops_key.clone();
        let reindex_url = format!("http://127.0.0.1:{port}/tg-stream/reindex?start_id=1");
        let enrich_url = format!("http://127.0.0.1:{port}/tg-stream/enrich?force=true");
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            loop {
                let mut r_req = enrich_http.post(&reindex_url);
                if let Some(ref key) = enrich_ops_key {
                    r_req = r_req.bearer_auth(key);
                }
                match r_req.send().await {
                    Ok(r) => info!("Auto-reindex started: HTTP {}", r.status()),
                    Err(e) => warn!("Auto-reindex request failed: {e}"),
                }
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                let mut req = enrich_http.post(&enrich_url);
                if let Some(ref key) = enrich_ops_key {
                    req = req.bearer_auth(key);
                }
                match req.send().await {
                    Ok(r) => info!("Auto-enrich completed: HTTP {}", r.status()),
                    Err(e) => warn!("Auto-enrich request failed: {e}"),
                }
                tokio::time::sleep(std::time::Duration::from_secs(24 * 60 * 60)).await;
            }
        });
    }

    let protected_routes = Router::new()
        .route("/tg-stream/catalog", get(get_catalog))
        .route("/tg-stream/search", get(search_catalog))
        .route("/tg-stream/progress", get(get_progress).post(save_progress))
        .route("/tg-stream/subtitles/:imdb_id", get(get_subtitles))
        .route("/tg-stream/upcoming", get(get_upcoming))
        .route("/tg-stream/trailer/:kind/:tmdb_id", get(get_trailer))
        .route(
            "/tg-stream/stream/:chat_id/:message_id/video.mp4",
            get(stream_placeholder),
        )
        .route("/tg-stream/crash", post(report_crash))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_auth));

    let app = Router::new()
        .route("/ping", get(ping))
        .route("/keepalive", get(ping))
        .route("/heartbeat", get(ping))
        .route("/health", get(health))
        .route("/tg-stream/review", get(get_review_queue))
        .route("/tg-stream/telegram-webhook", post(telegram_webhook))
        .route("/tg-stream/reconcile", post(reconcile))
        .route("/tg-stream/enrich", post(enrich_history))
        .route("/tg-stream/reindex", post(start_reindex))
        .route("/tg-stream/reindex/status", get(reindex_status))
        .route("/tg-stream/filenames", get(list_filenames))
        .route("/tg-stream/override", post(override_item))
        .route("/tg-stream/overrides", get(list_overrides))
        .route("/tg-stream/auth/login", post(auth_login))
        .route("/tg-stream/auth/register", post(auth_register))
        .route("/tg-stream/engine/config", get(engine_config))
        .route("/tg-stream/admin/users", get(admin_list_users).post(admin_create_user))
        .route("/tg-stream/admin/users/revoke", post(admin_revoke_user))
        .route("/tg-stream/admin/users/restore", post(admin_restore_user))
        .route("/tg-stream/admin/users/kick", post(admin_kick_user))
        .route("/tg-stream/admin/users/reset-password", post(admin_reset_password))
        .route("/tg-stream/admin/users/expiry", post(admin_set_expiry))
        .route("/tg-stream/auth/avatar/jishnu.png", get(serve_jishnu_avatar))
        .route("/tg-stream/item/:id", axum::routing::delete(delete_item))
        .merge(protected_routes)
        .layer(CorsLayer::permissive())
        .with_state(state);

    let addr = format!("0.0.0.0:{port}");
    info!("apex-tg-rust listening on http://{addr}");
    let listener = tokio::net::TcpListener::bind(&addr).await.expect("bind failed");
    axum::serve(listener, app).await.expect("server failed");
}

/// Forwards an app crash report to the admin's Telegram chat.
async fn report_crash(
    State(state): State<AppState>,
    axum::extract::Extension(user): axum::extract::Extension<AuthedUser>,
    body: String,
) -> StatusCode {
    static LAST_SENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let report: String = body.chars().take(3500).collect();
    warn!("App crash from {}: {report}", user.email);
    let (Some(token), Some(admin_id)) = (
        state.config.telegram_bot_token.clone(),
        std::env::var("ADMIN_TELEGRAM_USER_ID").ok().and_then(|s| s.trim().parse::<i64>().ok()),
    ) else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    // At most one message a minute, so a crash loop cannot flood the chat.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let last = LAST_SENT.load(std::sync::atomic::Ordering::Relaxed);
    if now.saturating_sub(last) < 60 {
        return StatusCode::TOO_MANY_REQUESTS;
    }
    LAST_SENT.store(now, std::sync::atomic::Ordering::Relaxed);
    let sent = state
        .http
        .post(format!("https://api.telegram.org/bot{token}/sendMessage"))
        .json(&json!({ "chat_id": admin_id, "text": format!("App crash ({})\n{report}", user.email) }))
        .send()
        .await;
    match sent {
        Ok(r) if r.status().is_success() => StatusCode::NO_CONTENT,
        _ => StatusCode::BAD_GATEWAY,
    }
}

async fn require_auth(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let bearer = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer ").or_else(|| s.strip_prefix("bearer ")))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let query_tok = req.uri().query().and_then(|q| {
        q.split('&')
            .filter_map(|kv| kv.split_once('='))
            .find(|(k, _)| *k == "token")
            .map(|(_, v)| v.trim())
            .filter(|s| !s.is_empty())
    });
    let Some(token) = bearer.or(query_tok) else {
        return Err(StatusCode::UNAUTHORIZED);
    };
    let Some(pg) = &state.pg else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let Some((email, role)) = pg.verify_token(token).await else {
        return Err(StatusCode::UNAUTHORIZED);
    };
    req.extensions_mut().insert(AuthedUser { email, role });
    Ok(next.run(req).await)
}

async fn ping() -> impl IntoResponse {
    Json(json!({ "status": "ok", "service": "apex-tg-rust", "alive": true }))
}

async fn health(State(state): State<AppState>) -> impl IntoResponse {
    let count = match &state.pg {
        Some(pg) => pg.count_items().await,
        None => state.db.count_items().unwrap_or(0),
    };
    Json(json!({
        "gateway": "healthy",
        "service": "apex-tg-rust",
        "database": if state.pg.is_some() { "supabase_postgres" } else { "sqlite" },
        "catalog_count": count,
        "multi_bot_pool_size": state.pool.len(),
        "cache_used_bytes": state.cache.used_bytes(),
        "allowed_chats": state.config.allowed_chat_ids.len(),
        "tmdb_configured": state.config.tmdb_api_key.is_some(),
        "mtproto_configured": state.config.telegram_api_id.is_some()
            && state.config.telegram_api_hash.is_some()
            && state.config.telegram_bot_token.is_some(),
    }))
}

fn normalize_title_key(title: &str) -> String {
    title
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

fn dedupe_catalog_items(items: Vec<CatalogItem>) -> Vec<CatalogItem> {
    let mut order: Vec<String> = Vec::new();
    let mut map: std::collections::HashMap<String, CatalogItem> = std::collections::HashMap::new();

    for item in items {
        let key = normalize_title_key(&item.title);
        if key.is_empty() {
            let fallback = format!("id_{}", item.id);
            if !map.contains_key(&fallback) {
                order.push(fallback.clone());
                map.insert(fallback, item);
            }
            continue;
        }
        if let Some(existing) = map.remove(&key) {
            // Prefer the richer entry (more episodes, has IMDb ID / poster) as primary
            let item_score = item.episodes.len() * 10
                + usize::from(item.imdb_id.as_deref().map_or(false, |s| !s.is_empty())) * 5
                + usize::from(item.poster_url.as_deref().map_or(false, |s| !s.is_empty())) * 3
                + usize::from(!item.episodes.is_empty()) * 4;
            let exist_score = existing.episodes.len() * 10
                + usize::from(existing.imdb_id.as_deref().map_or(false, |s| !s.is_empty())) * 5
                + usize::from(existing.poster_url.as_deref().map_or(false, |s| !s.is_empty())) * 3
                + usize::from(!existing.episodes.is_empty()) * 4;

            let (mut primary, secondary) = if item_score > exist_score {
                (item, existing)
            } else {
                (existing, item)
            };

            // Merge missing variants
            for v in secondary.variants {
                if !primary.variants.iter().any(|ev| ev.message_id == v.message_id && ev.chat_id == v.chat_id) {
                    primary.variants.push(v);
                }
            }
            // Merge missing episodes for series
            if !primary.episodes.is_empty() || !secondary.episodes.is_empty() {
                for ep in secondary.episodes {
                    if let Some(existing_ep) = primary.episodes.iter_mut().find(|e| e.season == ep.season && e.number == ep.number) {
                        for v in ep.variants {
                            if !existing_ep.variants.iter().any(|ev| ev.message_id == v.message_id && ev.chat_id == v.chat_id) {
                                existing_ep.variants.push(v);
                            }
                        }
                    } else {
                        primary.episodes.push(ep);
                    }
                }
                primary.episodes.sort_by_key(|e| (e.season, e.number));
            }
            map.insert(key, primary);
        } else {
            order.push(key.clone());
            map.insert(key, item);
        }
    }

    order.into_iter().filter_map(|k| map.remove(&k)).collect()
}

async fn get_catalog(State(state): State<AppState>) -> impl IntoResponse {
    const TTL: std::time::Duration = std::time::Duration::from_secs(45);
    {
        let guard = state.catalog_cache.read().await;
        if let Some((cached_at, cached_items)) = guard.as_ref() {
            if cached_at.elapsed() < TTL {
                return Json(CatalogResponse {
                    count: cached_items.len(),
                    items: cached_items.clone(),
                });
            }
        }
    }
    let raw_items = match &state.pg {
        Some(pg) => pg.list_items().await,
        None => state.db.list_items().unwrap_or_default(),
    };
    let items = dedupe_catalog_items(raw_items);
    {
        let mut guard = state.catalog_cache.write().await;
        *guard = Some((std::time::Instant::now(), items.clone()));
    }
    Json(CatalogResponse {
        count: items.len(),
        items,
    })
}

#[derive(Debug, Deserialize)]
struct SearchQuery {
    q: Option<String>,
}

async fn search_catalog(
    State(state): State<AppState>,
    Query(query): Query<SearchQuery>,
) -> impl IntoResponse {
    let q = query.q.unwrap_or_default();
    let items = match &state.pg {
        Some(pg) => {
            if q.trim().is_empty() {
                pg.list_items().await
            } else {
                pg.search_items(&q).await
            }
        }
        None => {
            if q.trim().is_empty() {
                state.db.list_items().unwrap_or_default()
            } else {
                state.db.search_items(&q).unwrap_or_default()
            }
        }
    };
    Json(CatalogResponse {
        count: items.len(),
        items,
    })
}

async fn get_progress(
    State(state): State<AppState>,
    Extension(user): Extension<AuthedUser>,
) -> impl IntoResponse {
    let items = match &state.pg {
        Some(pg) => pg.list_progress_for_user(&user.email).await,
        None => state.db.list_progress().unwrap_or_default(),
    };
    Json(json!({ "count": items.len(), "items": items }))
}

async fn save_progress(
    State(state): State<AppState>,
    Extension(user): Extension<AuthedUser>,
    Json(payload): Json<db::WatchProgress>,
) -> impl IntoResponse {
    if let Some(pg) = &state.pg {
        let _ = pg.save_progress_for_user(&user.email, &payload).await;
    } else {
        let _ = state.db.save_progress(&payload);
    }
    Json(json!({ "ok": true, "item_id": payload.item_id }))
}

#[derive(Debug, Deserialize)]
struct SubtitleQuery {
    season: Option<u32>,
    episode: Option<u32>,
}

async fn get_subtitles(
    State(state): State<AppState>,
    Path(imdb_id): Path<String>,
    Query(q): Query<SubtitleQuery>,
) -> impl IntoResponse {
    let tracks = subtitles::fetch_free_subtitles(&state.http, &imdb_id, q.season, q.episode).await;
    Json(json!({ "imdb_id": imdb_id, "count": tracks.len(), "subtitles": tracks }))
}

async fn get_review_queue(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !check_ops_auth(&headers, &state.config.ops_key) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" })));
    }
    let items = state.db.list_review().unwrap_or_default();
    (StatusCode::OK, Json(json!({ "count": items.len(), "items": items })))
}

async fn telegram_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(update): Json<TelegramWebhookUpdate>,
) -> impl IntoResponse {
    if let Some(secret) = &state.config.webhook_secret {
        let got = headers
            .get("x-telegram-bot-api-secret-token")
            .and_then(|v| v.to_str().ok());
        if got != Some(secret.as_str()) {
            return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "invalid webhook secret" })));
        }
    }

    if let Some(cb) = update.callback_query {
        let admin_id = std::env::var("ADMIN_TELEGRAM_USER_ID")
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok());
        let bot_token = state.config.telegram_bot_token.clone();
        if admin_id != Some(cb.from.id) {
            if let Some(tok) = bot_token {
                let _ = state
                    .http
                    .post(format!("https://api.telegram.org/bot{tok}/answerCallbackQuery"))
                    .json(&json!({ "callback_query_id": cb.id, "text": "Not authorized.", "show_alert": true }))
                    .send()
                    .await;
            }
            return (StatusCode::OK, Json(json!({ "ok": false, "error": "not authorized" })));
        }
        let data = cb.data.unwrap_or_default();
        let (approved, target_email) = if let Some(e) = data.strip_prefix("approve:") {
            (true, e.trim().to_ascii_lowercase())
        } else if let Some(e) = data.strip_prefix("reject:") {
            (false, e.trim().to_ascii_lowercase())
        } else {
            return (StatusCode::OK, Json(json!({ "ok": true, "ignored": "unknown callback" })));
        };
        if let Some(pg) = &state.pg {
            let _ = pg.set_approval_status(&target_email, approved).await;
            if let Some(fcm_token) = pg.get_fcm_token(&target_email).await {
                let http = state.http.clone();
                let email_for_push = target_email.clone();
                tokio::spawn(async move {
                    fcm::send_approval_push(http, fcm_token, email_for_push, approved).await;
                });
            }
        }
        let (label, access_line) = if approved {
            ("✅ Account Approved", "🔓 Access: Granted")
        } else {
            ("❌ Account Rejected", "🔒 Access: Denied")
        };
        if let Some(tok) = bot_token {
            let _ = state
                .http
                .post(format!("https://api.telegram.org/bot{tok}/answerCallbackQuery"))
                .json(&json!({ "callback_query_id": cb.id, "text": format!("{label}: {target_email}") }))
                .send()
                .await;
            if let Some(m) = cb.message {
                let _ = state
                    .http
                    .post(format!("https://api.telegram.org/bot{tok}/editMessageText"))
                    .json(&json!({
                        "chat_id": m.chat.id,
                        "message_id": m.message_id,
                        "text": format!("{label}\n━━━━━━━━━━━━━━━━━━━━\n📧 Email: {target_email}\n{access_line}"),
                    }))
                    .send()
                    .await;
            }
        }
        return (StatusCode::OK, Json(json!({ "ok": true, "approved": approved, "email": target_email })));
    }

    let msg = match update.channel_post.or(update.message) {
        Some(m) => m,
        None => return (StatusCode::OK, Json(json!({ "ok": true, "ignored": true }))),
    };

    // Handle admin slash commands strictly from ADMIN_TELEGRAM_USER_ID
    if let Some(text) = msg.text.as_deref() {
        let trimmed = text.trim();
        if trimmed.starts_with('/') {
            let admin_id = std::env::var("ADMIN_TELEGRAM_USER_ID")
                .ok()
                .and_then(|v| v.trim().parse::<i64>().ok());
            let from_id = msg.from.as_ref().map(|u| u.id);
            if admin_id.is_some() && from_id == admin_id {
                let reply = handle_admin_bot_command(&state, trimmed).await;
                if let Some(bot_token) = state.config.telegram_bot_token.as_deref() {
                    let url = format!("https://api.telegram.org/bot{bot_token}/sendMessage");
                    let _ = state
                        .http
                        .post(&url)
                        .json(&json!({
                            "chat_id": msg.chat.id,
                            "text": reply,
                        }))
                        .send()
                        .await;
                }
                return (StatusCode::OK, Json(json!({ "ok": true, "command": true })));
            }
            return (StatusCode::OK, Json(json!({ "ok": true, "ignored": "unauthorized_command" })));
        }
    }

    if !state.config.allowed_chat_ids.is_empty()
        && !state.config.allowed_chat_ids.contains(&msg.chat.id)
    {
        return (StatusCode::OK, Json(json!({ "ok": true, "ignored": "chat_not_allowed" })));
    }

    let media = match msg.video.or(msg.document) {
        Some(f) => f,
        None => return (StatusCode::OK, Json(json!({ "ok": true, "ignored": "no_media" }))),
    };

    let raw_label = media
        .file_name
        .clone()
        .or(msg.caption.clone())
        .unwrap_or_else(|| format!("Media {}", msg.message_id));

    let parsed = parse_media_meta(&raw_label);
    let resolved = resolve_imdb_then_tmdb(
        &state.http,
        &parsed,
        state.config.tmdb_api_key.as_deref(),
    )
    .await;

    let stream_url = format!(
        "{}/tg-stream/stream/{}/{}/video.mp4",
        state.config.public_base_url, msg.chat.id, msg.message_id
    );

    let canonical_id = metadata::canonical_item_id(
        parsed.is_series,
        &resolved.title,
        Some(&resolved.year),
        resolved.imdb_id.as_deref(),
        msg.chat.id,
        msg.message_id,
    );

    let incoming_variant = metadata::parse_stream_variant(
        &raw_label,
        media.file_size.unwrap_or(0),
        msg.chat.id,
        msg.message_id,
        stream_url.clone(),
    );

    let new_episode = EpisodeItem {
        season: parsed.season.unwrap_or(1),
        number: parsed.episode.unwrap_or(1),
        title: raw_label.clone(),
        duration: media
            .duration
            .map(|s| format!("{}m", s / 60))
            .unwrap_or_else(|| "HD".to_string()),
        chat_id: msg.chat.id,
        message_id: msg.message_id,
        stream_url: stream_url.clone(),
        overview: None,
        thumbnail_url: None,
        air_date: None,
        variants: vec![incoming_variant.clone()],
    };

    let existing_items = match &state.pg {
        Some(pg) => pg.list_items().await,
        None => state.db.list_items().unwrap_or_default(),
    };
    let existing_item = existing_items
        .into_iter()
        .find(|existing| existing.id == canonical_id);

    let mut movie_variants = existing_item
        .as_ref()
        .map(|e| e.variants.clone())
        .unwrap_or_default();
    if !parsed.is_series {
        metadata::merge_variant(&mut movie_variants, incoming_variant.clone());
    }

    let mut episodes = if parsed.is_series {
        existing_item
            .map(|existing| existing.episodes)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if parsed.is_series {
        if let Some(ep) = episodes
            .iter_mut()
            .find(|ep| ep.season == new_episode.season && ep.number == new_episode.number)
        {
            metadata::merge_variant(&mut ep.variants, incoming_variant.clone());
        } else {
            episodes.push(new_episode);
        }
        episodes.sort_by_key(|ep| (ep.season, ep.number));
    }

    let item = CatalogItem {
        id: canonical_id,
        title: resolved.title.clone(),
        eyebrow: format!(
            "TELEGRAM · {} · {}",
            resolved.source.to_uppercase(),
            if parsed.is_series { "SERIES" } else { "MOVIE" }
        ),
        genre: if parsed.is_series { "Series".to_string() } else { "Movie".to_string() },
        year: resolved.year,
        rating: resolved.rating,
        overview: resolved.overview,
        runtime: resolved.runtime,
        cast: resolved.cast,
        language: parsed.language.clone(),
        imdb_id: resolved.imdb_id,
        tmdb_id: resolved.tmdb_id,
        poster_url: resolved.poster_url,
        backdrop_url: resolved.backdrop_url,
        provider_name: None,
        provider_logo_url: None,
        chat_id: msg.chat.id,
        message_id: msg.message_id,
        stream_url,
        metadata_source: resolved.source,
        episodes,
        variants: movie_variants,
    };

    if let Some(pg) = &state.pg {
        if let Err(err) = pg.upsert_item(&item).await {
            warn!("Webhook failed to persist item {}: {err}", item.id);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": "failed to persist catalog item" })),
            );
        }
        if item.metadata_source == "parsed" {
            if let Err(err) = pg
                .enqueue_review(&db::ReviewEntry {
                    id: item.id.clone(),
                    chat_id: msg.chat.id,
                    message_id: msg.message_id,
                    raw_file_name: raw_label.clone(),
                    reason: "metadata_unmatched_imdb_and_tmdb".to_string(),
                    status: "review".to_string(),
                })
                .await
            {
                warn!("Webhook failed to enqueue review for {}: {err}", item.id);
            }
        }
    } else {
        if let Err(err) = state.db.upsert_item(&item) {
            warn!("Webhook failed to persist SQLite item {}: {err}", item.id);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": "failed to persist catalog item" })),
            );
        }
        if item.metadata_source == "parsed" {
            if let Err(err) = state.db.enqueue_review(&db::ReviewEntry {
                id: item.id.clone(),
                chat_id: msg.chat.id,
                message_id: msg.message_id,
                raw_file_name: raw_label.clone(),
                reason: "metadata_unmatched_imdb_and_tmdb".to_string(),
                status: "review".to_string(),
            }) {
                warn!("Webhook failed to enqueue SQLite review for {}: {err}", item.id);
            }
        }
    }

    info!("Indexed {} ({}) from chat {}", item.title, item.id, msg.chat.id);
    (StatusCode::OK, Json(json!({ "ok": true, "item_id": item.id })))
}

/// Fetches the best official YouTube trailer for a TMDB movie or TV series.
async fn get_trailer(
    State(state): State<AppState>,
    Path((kind, tmdb_id)): Path<(String, u64)>,
) -> impl IntoResponse {
    let Some(api_key) = state.config.tmdb_api_key.as_deref() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "TMDB_API_KEY not configured" })),
        );
    };

    let media_kind = if kind.eq_ignore_ascii_case("tv") || kind.eq_ignore_ascii_case("series") {
        "tv"
    } else {
        "movie"
    };
    let is_bearer = api_key.trim().starts_with("eyJ");
    let url = if is_bearer {
        format!("https://api.themoviedb.org/3/{media_kind}/{tmdb_id}/videos")
    } else {
        format!(
            "https://api.themoviedb.org/3/{media_kind}/{tmdb_id}/videos?api_key={}",
            api_key.trim()
        )
    };
    let req = if is_bearer {
        state.http.get(&url).bearer_auth(api_key.trim())
    } else {
        state.http.get(&url)
    };
    let Ok(resp) = req.send().await else {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": "TMDB request failed" })),
        );
    };
    let Ok(json) = resp.json::<serde_json::Value>().await else {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": "Invalid TMDB response" })),
        );
    };

    let best = json
        .get("results")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter()
                .filter(|v| v.get("site").and_then(|s| s.as_str()) == Some("YouTube"))
                .max_by_key(|v| {
                    let is_trailer = v.get("type").and_then(|s| s.as_str()) == Some("Trailer");
                    let is_official = v.get("official").and_then(|b| b.as_bool()).unwrap_or(false);
                    (if is_trailer { 10 } else { 0 }) + (if is_official { 5 } else { 0 })
                })
        });

    let Some(key) = best.and_then(|v| v.get("key")).and_then(|s| s.as_str()) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "No trailer found" })),
        );
    };

    let yt_url = format!("https://www.youtube.com/watch?v={key}");
    // Extract direct playable MP4 stream URL via yt-dlp (no download/ffmpeg, ~35 MB spike, exits immediately)
    let direct_url = tokio::process::Command::new("yt-dlp")
        .args(["-f", "best[ext=mp4]/best", "-g", "--no-playlist", "--no-warnings", &yt_url])
        .output()
        .await
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
        .filter(|s| s.starts_with("http"));

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "tmdb_id": tmdb_id,
            "kind": media_kind,
            "youtube_key": key,
            "youtube_url": yt_url,
            "direct_url": direct_url,
            "embed_url": format!("https://www.youtube.com/embed/{key}?autoplay=1&mute=1&controls=0&loop=1&playlist={key}"),
        })),
    )
}

static REINDEX_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static REINDEX_SCANNED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static REINDEX_INDEXED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static REINDEX_DEDUPED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

async fn reindex_status() -> impl IntoResponse {
    Json(json!({
        "running": REINDEX_RUNNING.load(std::sync::atomic::Ordering::Relaxed),
        "scanned": REINDEX_SCANNED.load(std::sync::atomic::Ordering::Relaxed),
        "indexed": REINDEX_INDEXED.load(std::sync::atomic::Ordering::Relaxed),
        "deduplicated": REINDEX_DEDUPED.load(std::sync::atomic::Ordering::Relaxed),
    }))
}

#[derive(Debug, Deserialize, Default)]
struct ReindexQuery {
    start_id: Option<i32>,
    end_id: Option<i32>,
    wipe: Option<bool>,
}

/// Scans @jellyfinx in 100-message MTProto batches in the background with
/// language-first IMDb/TMDB resolution and automatic movie/episode deduplication.
async fn start_reindex(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ReindexQuery>,
) -> impl IntoResponse {
    if !check_ops_auth(&headers, &state.config.ops_key) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "ok": false, "error": "unauthorized" })),
        );
    }
    if REINDEX_RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "reindex already running" })),
        );
    }
    REINDEX_SCANNED.store(0, std::sync::atomic::Ordering::Relaxed);
    REINDEX_INDEXED.store(0, std::sync::atomic::Ordering::Relaxed);
    REINDEX_DEDUPED.store(0, std::sync::atomic::Ordering::Relaxed);

    let start_id = q.start_id.unwrap_or(1).max(1);
    let end_id = q.end_id.map(|e| e.max(start_id));
    let should_wipe = q.wipe.unwrap_or(false);

    tokio::spawn(async move {
        let locked_overrides = match &state.pg {
            Some(pg) => pg.list_overrides().await,
            None => Vec::new(),
        };
        if should_wipe {
            if let Some(pg) = &state.pg {
                let _ = pg.clear_items().await;
                info!("Wiped media_items table in Supabase (kept {} locked overrides)", locked_overrides.len());
            }
        }
        let clients = state.mtproto.get_clients().await;
        let Some(client) = clients.values().next().cloned() else {
            REINDEX_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
            return;
        };
        let username = std::env::var("TELEGRAM_CHANNEL_USERNAME")
            .unwrap_or_else(|_| "jellyfinx".to_string());
        let username = username.trim().trim_start_matches('@');
        let Ok(Some(chat)) = client.resolve_username(username).await else {
            REINDEX_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
            return;
        };

        let mut seen_movies = std::collections::HashSet::<String>::new();
        let mut series_eps = std::collections::HashMap::<String, Vec<EpisodeItem>>::new();
        let mut season_titles_cache =
            std::collections::HashMap::<(u64, u32), std::collections::HashMap<u32, String>>::new();
        let mut batch_start = start_id;
        let mut empty_batches = 0usize;
        let mut errors = 0u64;
        loop {
            if let Some(limit) = end_id {
                if batch_start > limit {
                    break;
                }
            }
            let batch_end = match end_id {
                Some(limit) => (batch_start + 99).min(limit),
                None => batch_start + 99,
            };
            let ids: Vec<i32> = (batch_start..=batch_end).collect();
            batch_start = batch_end + 1;
            REINDEX_SCANNED.fetch_add(ids.len(), std::sync::atomic::Ordering::Relaxed);

            let Ok(messages) = client.get_messages_by_id(&chat, &ids).await else {
                errors += 1;
                if errors >= 5 {
                    warn!("Reindex aborting after {errors} consecutive Telegram errors");
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_secs(5 * errors)).await;
                batch_start = ids[0]; // retry the same batch
                continue;
            };
            errors = 0;
            if end_id.is_none() {
                if messages.iter().all(|m| m.is_none()) {
                    empty_batches += 1;
                    if empty_batches >= 3 {
                        break;
                    }
                    continue;
                } else {
                    empty_batches = 0;
                }
            }
            for msg in messages.into_iter().flatten() {
                let Some(grammers_client::types::Media::Document(doc)) = msg.media() else {
                    continue;
                };
                let mime = doc.mime_type().unwrap_or("");
                let name = doc.name();
                if !mime.starts_with("video/")
                    && !name.ends_with(".mkv")
                    && !name.ends_with(".mp4")
                    && !name.ends_with(".avi")
                {
                    continue;
                }
                let caption_text = msg.text();
                let raw_label = if !name.is_empty() {
                    name.to_string()
                } else {
                    caption_text.to_string()
                };
                if raw_label.trim().is_empty() {
                    continue;
                }

                let mut parsed = parse_media_meta(&raw_label);
                // Extract language from combined filename + caption (captions often carry "🔊 Malayalam" / "🎧 Audio: English")
                if parsed.language.is_none() && !caption_text.is_empty() {
                    let cap_parsed = parse_media_meta(caption_text);
                    if cap_parsed.language.is_some() {
                        parsed.language = cap_parsed.language;
                    }
                }
                let chat_id = chat.id();
                let msg_id = msg.id() as i64;
                let parsed_slug = parsed
                    .title
                    .to_ascii_lowercase()
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                    .collect::<String>()
                    .split('_')
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("_");
                let prelim_series_id = format!("series_{parsed_slug}");

                // Locked user override ALWAYS wins over automated extraction/IMDb/TMDB
                let matched_override = locked_overrides.iter().find(|ov| {
                    ov.locked
                        && ((ov.chat_id == Some(chat_id) && ov.message_id == Some(msg_id))
                            || ov.item_id == prelim_series_id
                            || ov.normalized_key.as_deref() == Some(parsed_slug.as_str()))
                });

                let (resolved, is_locked) = if let Some(ov) = matched_override {
                    parsed.title = ov.title.clone();
                    parsed.year = Some(ov.year.clone());
                    if ov.language.is_some() {
                        parsed.language = ov.language.clone();
                    }
                    parsed.is_series = ov.is_series;
                    let r = if let (Some(tid), Some(api_key)) =
                        (ov.tmdb_id, state.config.tmdb_api_key.as_deref())
                    {
                        let kind = if ov.is_series { "tv" } else { "movie" };
                        match metadata::fetch_tmdb_by_id(&state.http, kind, tid, api_key).await {
                            Some(mut m) => {
                                m.source = "manual_override".to_string();
                                m
                            }
                            None => resolve_imdb_then_tmdb(&state.http, &parsed, Some(api_key)).await,
                        }
                    } else {
                        let mut m = resolve_imdb_then_tmdb(
                            &state.http,
                            &parsed,
                            state.config.tmdb_api_key.as_deref(),
                        )
                        .await;
                        m.source = "manual_override".to_string();
                        m
                    };
                    (r, true)
                } else {
                    (
                        resolve_imdb_then_tmdb(
                            &state.http,
                            &parsed,
                            state.config.tmdb_api_key.as_deref(),
                        )
                        .await,
                        false,
                    )
                };

                let canonical_id = metadata::canonical_item_id(
                    parsed.is_series,
                    &resolved.title,
                    Some(&resolved.year),
                    resolved.imdb_id.as_deref(),
                    chat_id,
                    msg_id,
                );
                let _ = is_locked;
                let stream_url = format!(
                    "{}/tg-stream/stream/{}/{}/video.mp4",
                    state.config.public_base_url, chat_id, msg_id
                );
                let incoming_variant = metadata::parse_stream_variant(
                    doc.name(),
                    doc.size() as u64,
                    chat_id,
                    msg_id,
                    stream_url.clone(),
                );

                let episodes = if parsed.is_series {
                    let s = parsed.season.unwrap_or(1);
                    let e = parsed.episode.unwrap_or(1);
                    let list = series_eps.entry(canonical_id.clone()).or_default();
                    if let Some(existing_ep) = list.iter_mut().find(|ep| ep.season == s && ep.number == e) {
                        metadata::merge_variant(&mut existing_ep.variants, incoming_variant.clone());
                        REINDEX_DEDUPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        list.clone()
                    } else {
                        let real_ep_title = if let (Some(tid), Some(api_key)) =
                            (resolved.tmdb_id, state.config.tmdb_api_key.as_deref())
                        {
                            let cache_key = (tid, s);
                            if !season_titles_cache.contains_key(&cache_key) {
                                let titles =
                                    metadata::fetch_tmdb_season_titles(&state.http, tid, s, api_key)
                                        .await;
                                season_titles_cache.insert(cache_key, titles);
                            }
                            season_titles_cache
                                .get(&cache_key)
                                .and_then(|m| m.get(&e))
                                .cloned()
                                .unwrap_or_else(|| format!("Episode {e}"))
                        } else {
                            format!("Episode {e}")
                        };
                        list.push(EpisodeItem {
                            season: s,
                            number: e,
                            title: real_ep_title,
                            duration: doc
                                .duration()
                                .map(|d| format!("{} min", ((d / 60.0) as u64).max(1)))
                                .unwrap_or_else(|| "HD".to_string()),
                            chat_id,
                            message_id: msg_id,
                            stream_url: stream_url.clone(),
                            overview: None,
                            thumbnail_url: None,
                            air_date: None,
                            variants: vec![incoming_variant.clone()],
                        });
                        list.sort_by_key(|ep| (ep.season, ep.number));
                        list.clone()
                    }
                } else {
                    if !seen_movies.insert(canonical_id.clone()) {
                        REINDEX_DEDUPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if let Some(pg) = &state.pg {
                            let all = pg.list_items().await;
                            if let Some(mut existing) = all.into_iter().find(|it| it.id == canonical_id) {
                                metadata::merge_variant(&mut existing.variants, incoming_variant.clone());
                                let _ = pg.upsert_item(&existing).await;
                            }
                        } else if let Ok(all) = state.db.list_items() {
                            if let Some(mut existing) = all.into_iter().find(|it| it.id == canonical_id) {
                                metadata::merge_variant(&mut existing.variants, incoming_variant.clone());
                                let _ = state.db.upsert_item(&existing);
                            }
                        }
                        continue;
                    }
                    Vec::new()
                };

                let item = CatalogItem {
                    id: canonical_id,
                    title: resolved.title,
                    eyebrow: format!("TELEGRAM · {}", if parsed.is_series { "SERIES" } else { "MOVIE" }),
                    genre: if parsed.is_series { "Series".to_string() } else { "Movie".to_string() },
                    year: resolved.year,
                    rating: resolved.rating,
                    overview: resolved.overview,
                    runtime: resolved.runtime,
                    cast: resolved.cast,
                    language: parsed.language,
                    imdb_id: resolved.imdb_id,
                    tmdb_id: resolved.tmdb_id,
                    poster_url: resolved.poster_url,
                    backdrop_url: resolved.backdrop_url,
                    provider_name: None,
                    provider_logo_url: None,
                    chat_id,
                    message_id: msg_id,
                    stream_url,
                    metadata_source: resolved.source,
                    episodes,
                    variants: if parsed.is_series { Vec::new() } else { vec![incoming_variant] },
                };

                if let Some(pg) = &state.pg {
                    let _ = pg.upsert_item(&item).await;
                } else {
                    let _ = state.db.upsert_item(&item);
                }
                REINDEX_INDEXED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        REINDEX_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
        info!("Channel reindex completed");
    });

    (
        StatusCode::ACCEPTED,
        Json(json!({ "ok": true, "status": "started", "range": [start_id, end_id] })),
    )
}

/// Read-only helper returning raw doc.name() + caption from @jellyfinx to analyze filename patterns.
async fn list_filenames(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ReindexQuery>,
) -> impl IntoResponse {
    if !check_ops_auth(&headers, &state.config.ops_key) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "ok": false, "error": "unauthorized" })),
        );
    }
    let start_id = q.start_id.unwrap_or(1).max(1);
    let end_id = q.end_id.unwrap_or(500).max(start_id).min(start_id + 1999);
    let clients = state.mtproto.get_clients().await;
    let Some(client) = clients.values().next().cloned() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "MTProto unavailable" })),
        );
    };
    let username = std::env::var("TELEGRAM_CHANNEL_USERNAME")
        .unwrap_or_else(|_| "jellyfinx".to_string());
    let username = username.trim().trim_start_matches('@');
    let Ok(Some(chat)) = client.resolve_username(username).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "Channel not found" })),
        );
    };

    let mut files = Vec::new();
    let mut batch_start = start_id;
    while batch_start <= end_id {
        let batch_end = (batch_start + 99).min(end_id);
        let ids: Vec<i32> = (batch_start..=batch_end).collect();
        batch_start = batch_end + 1;
        let Ok(messages) = client.get_messages_by_id(&chat, &ids).await else {
            continue;
        };
        for msg in messages.into_iter().flatten() {
            let Some(grammers_client::types::Media::Document(doc)) = msg.media() else {
                continue;
            };
            let mime = doc.mime_type().unwrap_or("");
            let name = doc.name();
            if !mime.starts_with("video/")
                && !name.ends_with(".mkv")
                && !name.ends_with(".mp4")
                && !name.ends_with(".avi")
            {
                continue;
            }
            files.push(json!({
                "id": msg.id(),
                "name": name,
                "caption": msg.text(),
                "size_mb": (doc.size() as f64) / (1024.0 * 1024.0),
            }));
        }
    }
    (StatusCode::OK, Json(json!({ "ok": true, "count": files.len(), "files": files })))
}

#[derive(Debug, Deserialize)]
struct OverrideRequest {
    id: String,
    title: String,
    year: Option<String>,
    language: Option<String>,
    tmdb_id: Option<u64>,
    is_series: Option<bool>,
}

/// User-driven "Fix Match" override: saves to metadata_overrides and updates media_items
/// with exact TMDB details while preserving Telegram stream URLs and episodes.
async fn override_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<OverrideRequest>,
) -> impl IntoResponse {
    if !check_ops_auth(&headers, &state.config.ops_key) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "ok": false, "error": "unauthorized" })),
        );
    }
    let Some(tmdb_key) = state.config.tmdb_api_key.as_deref() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "TMDB_API_KEY not configured" })),
        );
    };

    let items = match &state.pg {
        Some(pg) => pg.list_items().await,
        None => state.db.list_items().unwrap_or_default(),
    };
    let Some(mut item) = items.into_iter().find(|it| it.id == req.id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "Item not found" })),
        );
    };

    let is_series = req
        .is_series
        .unwrap_or_else(|| item.genre.eq_ignore_ascii_case("Series") || item.episodes.len() > 1);
    let kind = if is_series { "tv" } else { "movie" };

    let resolved = if let Some(tid) = req.tmdb_id {
        metadata::fetch_tmdb_by_id(&state.http, kind, tid, tmdb_key).await
    } else {
        let mut parsed = parse_media_meta(&req.title);
        parsed.title = req.title.clone();
        parsed.year = req.year.clone().filter(|s| !s.trim().is_empty());
        parsed.language = req.language.clone().filter(|s| !s.trim().is_empty());
        parsed.is_series = is_series;
        Some(resolve_imdb_then_tmdb(&state.http, &parsed, Some(tmdb_key)).await)
    };

    let Some(res) = resolved else {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": "Could not resolve TMDB match" })),
        );
    };

    item.title = if !res.title.is_empty() { res.title } else { req.title.clone() };
    item.year = res.year;
    item.genre = if is_series { "Series".to_string() } else { "Movie".to_string() };
    item.eyebrow = format!("TELEGRAM · {}", if is_series { "SERIES" } else { "MOVIE" });
    item.rating = res.rating;
    item.overview = res.overview;
    item.runtime = res.runtime;
    item.cast = res.cast;
    item.language = req.language.clone().filter(|s| !s.trim().is_empty());
    if res.imdb_id.is_some() {
        item.imdb_id = res.imdb_id;
    }
    if res.tmdb_id.is_some() {
        item.tmdb_id = res.tmdb_id;
    }
    if res.poster_url.is_some() {
        item.poster_url = res.poster_url.clone();
    }
    item.backdrop_url = res.backdrop_url.or(res.poster_url);
    item.metadata_source = "manual_override".to_string();

    if let Some(pg) = &state.pg {
        let norm_key = item
            .title
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect::<String>()
            .split('_')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("_");
        let _ = pg
            .save_override(
                &item.id,
                Some(&norm_key),
                Some(item.chat_id),
                Some(item.message_id),
                &req.title,
                &item.year,
                item.language.as_deref(),
                item.tmdb_id,
                is_series,
            )
            .await;
        let _ = pg.upsert_item(&item).await;
    } else {
        let _ = state.db.upsert_item(&item);
    }

    (StatusCode::OK, Json(json!({ "ok": true, "locked": true, "item": item })))
}

async fn list_overrides(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !check_ops_auth(&headers, &state.config.ops_key) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "ok": false, "error": "unauthorized" })),
        );
    }
    let items = match &state.pg {
        Some(pg) => pg.list_overrides().await,
        None => Vec::new(),
    };
    (StatusCode::OK, Json(json!({ "ok": true, "count": items.len(), "overrides": items })))
}

#[derive(Debug, Deserialize)]
struct LoginRequest {
    email: String,
    password: String,
}

async fn auth_login(
    State(state): State<AppState>,
    Json(req): Json<LoginRequest>,
) -> impl IntoResponse {
    let email = req.email.trim().to_ascii_lowercase();
    let password = req.password;
    if email.is_empty() || password.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "Email and password are required" })),
        );
    }
    let Some(pg) = &state.pg else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "Database unavailable" })),
        );
    };
    match pg.verify_login(&email, &password).await {
        Some((display_name, profile_image_url, token)) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "email": email,
                "display_name": display_name,
                "profile_image_url": profile_image_url,
                "token": token,
            })),
        ),
        None => match pg.get_approval_status(&email).await.as_deref() {
            Some("pending") => (
                StatusCode::FORBIDDEN,
                Json(json!({ "ok": false, "error": "Your account is pending admin approval." })),
            ),
            Some("rejected") => (
                StatusCode::FORBIDDEN,
                Json(json!({ "ok": false, "error": "Your registration request was declined." })),
            ),
            _ => (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "ok": false, "error": "Invalid email or password" })),
            ),
        },
    }
}

#[derive(Debug, Deserialize, Default)]
struct UpcomingQuery {
    region: Option<String>,
    kind: Option<String>,
    lang: Option<String>,
}

async fn get_upcoming(
    State(state): State<AppState>,
    Query(q): Query<UpcomingQuery>,
) -> impl IntoResponse {
    let Some(api_key) = state.config.tmdb_api_key.as_deref() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "TMDB_API_KEY not configured", "items": [] })),
        );
    };
    let region = q.region.unwrap_or_else(|| "IN".to_string()).to_uppercase();
    let kind_filter = q.kind.unwrap_or_else(|| "all".to_string()).to_lowercase();
    let lang_filter = q.lang.unwrap_or_else(|| "all".to_string()).to_lowercase();

    let all = state.upcoming_cache.get_or_fetch(&state.http, api_key, &region).await;
    let items: Vec<_> = all
        .into_iter()
        .filter(|it| kind_filter == "all" || it.kind == kind_filter)
        .filter(|it| lang_filter == "all" || it.language.eq_ignore_ascii_case(&lang_filter))
        .collect();

    (
        StatusCode::OK,
        Json(json!({ "ok": true, "region": region, "count": items.len(), "items": items })),
    )
}

async fn serve_jishnu_avatar() -> impl IntoResponse {
    match tokio::fs::read("/usr/local/share/profile_jishnu.png").await {
        Ok(bytes) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "image/png")],
            bytes,
        )
            .into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "avatar not found").into_response(),
    }
}

async fn delete_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if !check_ops_auth(&headers, &state.config.ops_key) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" })));
    }
    let _ = state.db.delete_item(&id);
    if let Some(pg) = &state.pg {
        let _ = pg.delete_item(&id).await;
    }
    (StatusCode::OK, Json(json!({ "ok": true, "deleted": id })))
}

async fn reconcile(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !check_ops_auth(&headers, &state.config.ops_key) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" })));
    }
    let count = state.db.count_items().unwrap_or(0);
    (StatusCode::OK, Json(json!({ "ok": true, "reconciled": count })))
}

/// Re-enriches all existing catalog items in Supabase/SQLite using TMDB_API_KEY.
#[derive(Debug, Default, Deserialize)]
struct EnrichQuery {
    #[serde(default)]
    force: bool,
}

async fn enrich_history(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<EnrichQuery>,
) -> impl IntoResponse {
    if !check_ops_auth(&headers, &state.config.ops_key) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" })));
    }
    let tmdb_key = state.config.tmdb_api_key.as_deref();
    if tmdb_key.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "TMDB_API_KEY not set on server" })),
        );
    }

    let items = match &state.pg {
        Some(pg) => pg.list_items().await,
        None => state.db.list_items().unwrap_or_default(),
    };

    let checked = items.len();
    let mut enriched = 0usize;
    let force = query.force;

    for mut item in items {
        let is_manual = item.metadata_source == "manual_override";
        let raw_source = if force && !is_manual {
            item.variants
                .iter()
                .map(|v| v.file_name.trim())
                .find(|s| !s.is_empty())
                .unwrap_or(item.title.as_str())
                .to_string()
        } else {
            item.title.clone()
        };
        let mut parsed = parse_media_meta(&raw_source);
        if !(force && !is_manual) && parsed.imdb_id.is_none() {
            parsed.imdb_id = item.imdb_id.clone();
        }
        if parsed.year.is_none() && !item.year.is_empty() && item.year != "—" && !(force && !is_manual) {
            parsed.year = Some(item.year.clone());
        }
        if parsed.language.is_none() {
            parsed.language = item.language.clone();
        }
        if item.genre.eq_ignore_ascii_case("Series") || item.episodes.len() > 1 {
            parsed.is_series = true;
        }
        let resolved = if is_manual && item.tmdb_id.is_some() {
            let tid = item.tmdb_id.unwrap();
            let kind = if item.genre.starts_with("Series") || !item.episodes.is_empty() {
                "tv"
            } else {
                "movie"
            };
            match metadata::fetch_tmdb_by_id(&state.http, kind, tid, tmdb_key.unwrap()).await {
                Some(mut r) => {
                    r.source = "manual_override".to_string();
                    r
                }
                None => resolve_imdb_then_tmdb(&state.http, &parsed, tmdb_key).await,
            }
        } else {
            resolve_imdb_then_tmdb(&state.http, &parsed, tmdb_key).await
        };

        let mut updated = false;
        if !resolved.overview.contains("Add TMDB_API_KEY") && !resolved.overview.trim().is_empty() {
            item.overview = resolved.overview;
            updated = true;
        }
        if !resolved.cast.is_empty() {
            item.cast = resolved.cast;
            updated = true;
        }
        if resolved.runtime.is_some() {
            item.runtime = resolved.runtime;
            updated = true;
        }
        if resolved.tmdb_id.is_some() {
            item.tmdb_id = resolved.tmdb_id;
            updated = true;
        }
        // Populate real TMDB theme genres (e.g. "Movie · Comedy · Action" / "Series · Thriller · Drama")
        if let (Some(tid), Some(api_key)) = (item.tmdb_id, tmdb_key) {
            let kind = if item.genre.starts_with("Series") || !item.episodes.is_empty() {
                "tv"
            } else {
                "movie"
            };
            let genres = metadata::fetch_tmdb_genres(&state.http, kind, tid, api_key).await;
            if !genres.is_empty() {
                let base = if kind == "tv" { "Series" } else { "Movie" };
                item.genre = format!("{base} · {}", genres.join(" · "));
                updated = true;
            }
            // Priority: US flatrate -> IN flatrate -> US rent/buy -> IN rent/buy (avoids Play Store overriding real OTT apps)
            let provider = if let Some(p) =
                metadata::fetch_tmdb_watch_provider(&state.http, kind, tid, "US", api_key, true).await
            {
                Some(p)
            } else if let Some(p) =
                metadata::fetch_tmdb_watch_provider(&state.http, kind, tid, "IN", api_key, true).await
            {
                Some(p)
            } else if let Some(p) =
                metadata::fetch_tmdb_watch_provider(&state.http, kind, tid, "US", api_key, false).await
            {
                Some(p)
            } else {
                metadata::fetch_tmdb_watch_provider(&state.http, kind, tid, "IN", api_key, false).await
            };
            if let Some((pname, plogo)) = provider {
                item.provider_name = Some(pname);
                item.provider_logo_url = Some(plogo);
                updated = true;
            }
        }
        // Fill real TMDB episode titles, descriptions, still thumbnails, and air dates for every series episode
        if !item.episodes.is_empty() {
            if let (Some(tid), Some(api_key)) = (item.tmdb_id, tmdb_key) {
                let mut season_cache =
                    std::collections::HashMap::<u32, std::collections::HashMap<u32, metadata::TmdbEpisodeMeta>>::new();
                for ep in item.episodes.iter_mut() {
                    if !season_cache.contains_key(&ep.season) {
                        let details =
                            metadata::fetch_tmdb_season_details(&state.http, tid, ep.season, api_key)
                                .await;
                        season_cache.insert(ep.season, details);
                    }
                    if let Some(meta) = season_cache
                        .get(&ep.season)
                        .and_then(|m| m.get(&ep.number))
                    {
                        ep.title = meta.title.clone();
                        ep.overview = meta.overview.clone();
                        ep.thumbnail_url = meta.thumbnail_url.clone();
                        ep.air_date = meta.air_date.clone();
                        updated = true;
                    }
                }
            }
        }
        let force_replace = force && !is_manual;
        if updated || force_replace {
            if force_replace || item.year == "—" || item.year.is_empty() {
                if !resolved.year.is_empty() && resolved.year != "—" {
                    item.year = resolved.year;
                }
            }
            if !resolved.rating.is_empty() && resolved.rating != "—" && resolved.rating != "IMDb" {
                item.rating = resolved.rating;
            }
            if (force_replace && resolved.poster_url.is_some()) || item.poster_url.is_none() {
                item.poster_url = resolved.poster_url;
            }
            if (force_replace && resolved.backdrop_url.is_some()) || item.backdrop_url.is_none() {
                item.backdrop_url = resolved.backdrop_url;
            }
            if (force_replace && resolved.imdb_id.is_some()) || item.imdb_id.is_none() {
                item.imdb_id = resolved.imdb_id;
            }
            if (force_replace && resolved.tmdb_id.is_some()) || item.tmdb_id.is_none() {
                item.tmdb_id = resolved.tmdb_id;
            }
            item.metadata_source = resolved.source;

            if let Some(pg) = &state.pg {
                let _ = pg.upsert_item(&item).await;
            } else {
                let _ = state.db.upsert_item(&item);
            }
            enriched += 1;
        }
    }

    info!("Enriched {enriched}/{checked} catalog items via TMDB");
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "checked": checked, "enriched": enriched })),
    )
}

/// Live zero-disk MTProto video streaming route with HTTP 206 Range support.
async fn stream_placeholder(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((chat_id, message_id)): Path<(i64, i64)>,
) -> axum::response::Response {
    let range_header = headers
        .get(axum::http::header::RANGE)
        .and_then(|v| v.to_str().ok());
    let resp = state
        .mtproto
        .stream_video(chat_id, message_id, range_header, &state.pool, &state.cache)
        .await;
    if resp.status() == StatusCode::NOT_FOUND {
        let prune_pg = state.pg.clone();
        let prune_db = state.db.clone();
        tokio::spawn(async move {
            prune_deleted_message(prune_pg, prune_db, chat_id, message_id).await;
        });
    }
    resp
}

async fn prune_deleted_message(
    pg: Option<pg::PgCatalog>,
    db: db::CatalogDb,
    chat_id: i64,
    message_id: i64,
) {
    let items = match &pg {
        Some(p) => p.list_items().await,
        None => db.list_items().unwrap_or_default(),
    };
    for mut item in items {
        let orig_variants = item.variants.len();
        item.variants.retain(|v| !(v.chat_id == chat_id && v.message_id == message_id));
        let orig_eps = item.episodes.len();
        for ep in &mut item.episodes {
            ep.variants.retain(|v| !(v.chat_id == chat_id && v.message_id == message_id));
        }
        item.episodes.retain(|ep| !(ep.chat_id == chat_id && ep.message_id == message_id && ep.variants.is_empty()));
        let top_removed = item.chat_id == chat_id && item.message_id == message_id;
        let changed = top_removed || item.variants.len() != orig_variants || item.episodes.len() != orig_eps;
        if !changed {
            continue;
        }
        if item.episodes.is_empty() && item.variants.is_empty() && top_removed {
            info!("Pruning deleted Telegram item {} (chat={chat_id}, msg={message_id})", item.id);
            let _ = db.delete_item(&item.id);
            if let Some(ref p) = pg {
                let _ = p.delete_item(&item.id).await;
            }
        } else {
            if top_removed {
                if let Some(next_v) = item.variants.first() {
                    item.chat_id = next_v.chat_id;
                    item.message_id = next_v.message_id;
                    item.stream_url = next_v.stream_url.clone();
                } else if let Some(next_ep) = item.episodes.first() {
                    item.chat_id = next_ep.chat_id;
                    item.message_id = next_ep.message_id;
                    item.stream_url = next_ep.stream_url.clone();
                }
            }
            info!("Updated item {} after removing deleted Telegram msg={message_id}", item.id);
            let _ = db.upsert_item(&item);
            if let Some(ref p) = pg {
                let _ = p.upsert_item(&item).await;
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct AdminEmailReq {
    email: String,
}

#[derive(Debug, Deserialize)]
struct AdminCreateUserReq {
    email: String,
    password: String,
    display_name: Option<String>,
    role: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AdminResetPassReq {
    email: String,
    password: String,
}

#[derive(Debug, Deserialize)]
struct AdminExpiryReq {
    email: String,
    expires_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct RegisterRequest {
    email: String,
    password: String,
    name: String,
    #[serde(default)]
    profile_image_url: Option<String>,
    #[serde(default)]
    fcm_token: Option<String>,
}

async fn auth_register(
    State(state): State<AppState>,
    Json(req): Json<RegisterRequest>,
) -> impl IntoResponse {
    let email = req.email.trim().to_ascii_lowercase();
    let name = req.name.trim();
    if !email.contains('@') || email.len() < 5 {
        return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": "Invalid email address" })));
    }
    if req.password.len() < 6 {
        return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": "Password must be at least 6 characters" })));
    }
    if name.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": "Name is required" })));
    }
    let Some(pg) = &state.pg else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "ok": false, "error": "Database unavailable" })));
    };
    match pg.register_user(&email, &req.password, name).await {
        Ok(true) => {}
        Ok(false) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "ok": false, "error": "An account with this email already exists" })),
            );
        }
        Err(err) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": err.to_string() })));
        }
    }
    if let Some(tok) = req.fcm_token.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let _ = pg.set_fcm_token(&email, tok).await;
    }
    // Notify admin in Telegram with Approve / Reject inline buttons
    if let (Some(tok), Some(admin_id)) = (
        state.config.telegram_bot_token.clone(),
        std::env::var("ADMIN_TELEGRAM_USER_ID").ok().and_then(|s| s.trim().parse::<i64>().ok()),
    ) {
        let msg_text = format!(
            "🆕 New Account Request\n━━━━━━━━━━━━━━━━━━━━\n👤 Name: {name}\n📧 Email: {email}\n⏳ Status: Pending Approval"
        );
        let reply_markup = json!({
            "inline_keyboard": [[
                { "text": "✅ Approve", "callback_data": format!("approve:{email}") },
                { "text": "❌ Reject", "callback_data": format!("reject:{email}") }
            ]]
        });
        let http = state.http.clone();
        tokio::spawn(async move {
            match http
                .post(format!("https://api.telegram.org/bot{tok}/sendMessage"))
                .json(&json!({
                    "chat_id": admin_id,
                    "text": msg_text,
                    "reply_markup": reply_markup,
                }))
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => {
                    info!("Sent Telegram approval request to admin {admin_id}");
                }
                Ok(r) => {
                    warn!("Telegram approval sendMessage failed: HTTP {}", r.status());
                }
                Err(e) => {
                    warn!("Telegram approval sendMessage error: {e}");
                }
            }
        });
    } else {
        warn!("Skipping Telegram approval notification: missing bot token or ADMIN_TELEGRAM_USER_ID");
    }

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "ok": true,
            "pending": true,
            "email": email,
            "display_name": name,
            "message": "Registration submitted. Waiting for admin approval.",
        })),
    )
}

async fn engine_config(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let bearer = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim)
        .unwrap_or("");
    let Some(pg) = &state.pg else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "ok": false, "error": "Database unavailable" })));
    };
    match pg.verify_token(bearer).await {
        None => {
            return (StatusCode::UNAUTHORIZED, Json(json!({ "ok": false, "error": "unauthorized" })));
        }
        Some(_) => {}
    }
    let Some(api_id) = state.config.telegram_api_id.as_deref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "ok": false, "error": "api_id not configured" })));
    };
    let Some(api_hash) = state.config.telegram_api_hash.as_deref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "ok": false, "error": "api_hash not configured" })));
    };
    let mut tokens = state.config.multi_bot_tokens.clone();
    if tokens.is_empty() {
        if let Some(primary) = state.config.telegram_bot_token.as_deref() {
            tokens.push(primary.to_string());
        }
    }
    let channel = std::env::var("TELEGRAM_CHANNEL_USERNAME")
        .unwrap_or_else(|_| "jellyfinx".to_string())
        .trim_start_matches('@')
        .to_string();
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "api_id": api_id,
            "api_hash": api_hash,
            "bot_tokens": tokens.join(","),
            "channel": channel,
        })),
    )
}

async fn admin_list_users(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !check_ops_auth(&headers, &state.config.ops_key) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "ok": false, "error": "unauthorized" })));
    }
    let Some(pg) = &state.pg else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "ok": false, "error": "Postgres unavailable" })));
    };
    let users = pg.list_users().await;
    (StatusCode::OK, Json(json!({ "ok": true, "count": users.len(), "users": users })))
}

async fn admin_create_user(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<AdminCreateUserReq>,
) -> impl IntoResponse {
    if !check_ops_auth(&headers, &state.config.ops_key) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "ok": false, "error": "unauthorized" })));
    }
    let Some(pg) = &state.pg else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "ok": false, "error": "Postgres unavailable" })));
    };
    let name = req.display_name.as_deref().unwrap_or("Member");
    let role = req.role.as_deref().unwrap_or("user");
    match pg.create_user(&req.email, &req.password, name, role).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true, "email": req.email.trim().to_ascii_lowercase() }))),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": err.to_string() }))),
    }
}

async fn admin_revoke_user(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<AdminEmailReq>,
) -> impl IntoResponse {
    if !check_ops_auth(&headers, &state.config.ops_key) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "ok": false, "error": "unauthorized" })));
    }
    let Some(pg) = &state.pg else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "ok": false, "error": "Postgres unavailable" })));
    };
    match pg.set_user_active(&req.email, false).await {
        Ok(n) => (StatusCode::OK, Json(json!({ "ok": true, "updated": n }))),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": err.to_string() }))),
    }
}

async fn admin_restore_user(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<AdminEmailReq>,
) -> impl IntoResponse {
    if !check_ops_auth(&headers, &state.config.ops_key) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "ok": false, "error": "unauthorized" })));
    }
    let Some(pg) = &state.pg else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "ok": false, "error": "Postgres unavailable" })));
    };
    match pg.set_user_active(&req.email, true).await {
        Ok(n) => (StatusCode::OK, Json(json!({ "ok": true, "updated": n }))),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": err.to_string() }))),
    }
}

async fn admin_kick_user(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<AdminEmailReq>,
) -> impl IntoResponse {
    if !check_ops_auth(&headers, &state.config.ops_key) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "ok": false, "error": "unauthorized" })));
    }
    let Some(pg) = &state.pg else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "ok": false, "error": "Postgres unavailable" })));
    };
    match pg.kick_user(&req.email).await {
        Ok(n) => (StatusCode::OK, Json(json!({ "ok": true, "updated": n }))),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": err.to_string() }))),
    }
}

async fn admin_reset_password(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<AdminResetPassReq>,
) -> impl IntoResponse {
    if !check_ops_auth(&headers, &state.config.ops_key) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "ok": false, "error": "unauthorized" })));
    }
    let Some(pg) = &state.pg else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "ok": false, "error": "Postgres unavailable" })));
    };
    match pg.reset_user_password(&req.email, &req.password).await {
        Ok(n) => (StatusCode::OK, Json(json!({ "ok": true, "updated": n }))),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": err.to_string() }))),
    }
}

async fn admin_set_expiry(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<AdminExpiryReq>,
) -> impl IntoResponse {
    if !check_ops_auth(&headers, &state.config.ops_key) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "ok": false, "error": "unauthorized" })));
    }
    let Some(pg) = &state.pg else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "ok": false, "error": "Postgres unavailable" })));
    };
    match pg.set_user_expiry(&req.email, req.expires_at).await {
        Ok(n) => (StatusCode::OK, Json(json!({ "ok": true, "updated": n }))),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": err.to_string() }))),
    }
}

async fn handle_admin_bot_command(state: &AppState, text: &str) -> String {
    let Some(pg) = &state.pg else {
        return "Postgres is unavailable right now.".to_string();
    };
    let parts: Vec<&str> = text.split_whitespace().collect();
    let cmd = parts.first().copied().unwrap_or("").split('@').next().unwrap_or("").to_ascii_lowercase();
    match cmd.as_str() {
        "/start" | "/help" => {
            "Admin Commands:\n\
             /users - List all users\n\
             /adduser <email> <password> [name]\n\
             /revoke <email> - Ban & kick user\n\
             /restore <email> - Re-enable user\n\
             /kick <email> - Force logout\n\
             /resetpass <email> <newpass>\n\
             /expire <email> <days>d|off".to_string()
        }
        "/users" => {
            let users = pg.list_users().await;
            if users.is_empty() {
                return "No users found.".to_string();
            }
            let mut out = format!("👥 Registered Users ({})\n━━━━━━━━━━━━━━━━━━━━\n", users.len());
            for (idx, u) in users.into_iter().enumerate() {
                let status = if u.is_active { "✅ Active" } else { "⛔ Revoked" };
                let name = if u.display_name.trim().is_empty() { "Unnamed" } else { u.display_name.trim() };
                out.push_str(&format!("\n{}. {}\n   📧 {}\n   {}\n", idx + 1, name, u.email, status));
            }
            out
        }
        "/adduser" => {
            if parts.len() < 3 {
                return "Usage: /adduser <email> <password> [name]".to_string();
            }
            let email = parts[1];
            let pass = parts[2];
            let name = if parts.len() > 3 { parts[3..].join(" ") } else { "Member".to_string() };
            match pg.create_user(email, pass, &name, "user").await {
                Ok(()) => format!("Created/updated user: {email} ({name})"),
                Err(e) => format!("Error: {e}"),
            }
        }
        "/revoke" => {
            let Some(email) = parts.get(1) else {
                return "Usage: /revoke <email>".to_string();
            };
            match pg.set_user_active(email, false).await {
                Ok(0) => format!("User not found: {email}"),
                Ok(_) => format!("Revoked & kicked: {email}"),
                Err(e) => format!("Error: {e}"),
            }
        }
        "/restore" => {
            let Some(email) = parts.get(1) else {
                return "Usage: /restore <email>".to_string();
            };
            match pg.set_user_active(email, true).await {
                Ok(0) => format!("User not found: {email}"),
                Ok(_) => format!("Restored access: {email}"),
                Err(e) => format!("Error: {e}"),
            }
        }
        "/kick" => {
            let Some(email) = parts.get(1) else {
                return "Usage: /kick <email>".to_string();
            };
            match pg.kick_user(email).await {
                Ok(0) => format!("User not found: {email}"),
                Ok(_) => format!("Kicked (forced logout): {email}"),
                Err(e) => format!("Error: {e}"),
            }
        }
        "/resetpass" => {
            if parts.len() < 3 {
                return "Usage: /resetpass <email> <newpass>".to_string();
            }
            match pg.reset_user_password(parts[1], parts[2]).await {
                Ok(0) => format!("User not found: {}", parts[1]),
                Ok(_) => format!("Password reset & logged out: {}", parts[1]),
                Err(e) => format!("Error: {e}"),
            }
        }
        "/expire" => {
            if parts.len() < 3 {
                return "Usage: /expire <email> <days>d|off".to_string();
            }
            let email = parts[1];
            let exp_arg = parts[2].to_ascii_lowercase();
            let expires_at = if exp_arg == "off" || exp_arg == "none" {
                None
            } else {
                let days: i64 = match exp_arg.trim_end_matches('d').parse() {
                    Ok(d) if d > 0 => d,
                    _ => return "Invalid duration. Use e.g. 30d or off.".to_string(),
                };
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64;
                Some(now + days * 86_400)
            };
            match pg.set_user_expiry(email, expires_at).await {
                Ok(0) => format!("User not found: {email}"),
                Ok(_) => match expires_at {
                    None => format!("Expiry removed for: {email}"),
                    Some(_) => format!("Set expiry ({exp_arg}) for: {email}"),
                },
                Err(e) => format!("Error: {e}"),
            }
        }
        _ => "Unknown command. Send /help for available commands.".to_string(),
    }
}
