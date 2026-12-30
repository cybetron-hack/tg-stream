use crate::cache::ChunkCache;
use crate::config::AppConfig;
use crate::pool::BotPool;
use crate::ranges::{parse_range, RangeError};
use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use grammers_client::types::Downloadable;
use grammers_client::{Client, Config as GrammersConfig, InitParams};
use grammers_session::Session;
use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{info, warn};

const CHUNK_SIZE: u64 = 512 * 1024; // 512 KiB (Telegram MTProto max chunk size)
const STRIPE_WINDOW: usize = 6; // Fetch up to 6 chunks in parallel across the bot pool

type MediaCacheKey = (String, i64, i64); // (client_id, chat_id, message_id)
type MediaCacheVal = (grammers_client::types::Media, u64);

/// Multi-bot Telegram MTProto streamer with:
/// - Parallel chunk striping (up to 6 bots fetching consecutive 512 KiB chunks simultaneously)
/// - HTTP 206 Partial Content + Content-Length + Content-Range + 416
/// - Shared bounded LRU chunk cache (0 ms hits on seek/probe)
/// - Per-bot cached Media handle (skips resolve_username + get_messages_by_id on every seek)
/// - Automatic per-chunk failover across healthy bots
#[derive(Clone)]
pub struct MtprotoStreamer {
    clients: Arc<RwLock<HashMap<String, Client>>>,
    media_cache: Arc<RwLock<HashMap<MediaCacheKey, MediaCacheVal>>>,
    config: Arc<AppConfig>,
}

impl MtprotoStreamer {
    pub fn new(config: Arc<AppConfig>) -> Self {
        Self {
            clients: Arc::new(RwLock::new(HashMap::new())),
            media_cache: Arc::new(RwLock::new(HashMap::new())),
            config,
        }
    }

    async fn connect_one(
        id: String,
        api_id: i32,
        api_hash: String,
        bot_token: String,
    ) -> Option<(String, Client)> {
        info!("Connecting grammers MTProto client [{id}]...");
        let connect_res = tokio::time::timeout(
            std::time::Duration::from_secs(12),
            Client::connect(GrammersConfig {
                session: Session::new(),
                api_id,
                api_hash,
                params: InitParams::default(),
            }),
        )
        .await;
        let client = match connect_res {
            Ok(Ok(c)) => c,
            Ok(Err(err)) => {
                warn!("MTProto [{id}] connect failed: {err}");
                return None;
            }
            Err(_) => {
                warn!("MTProto [{id}] connect timed out after 12s");
                return None;
            }
        };

        let sign_in_res = tokio::time::timeout(
            std::time::Duration::from_secs(12),
            client.bot_sign_in(&bot_token),
        )
        .await;
        match sign_in_res {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                warn!("MTProto [{id}] bot_sign_in failed: {err}");
                return None;
            }
            Err(_) => {
                warn!("MTProto [{id}] bot_sign_in timed out after 12s");
                return None;
            }
        }

        let runner_client = client.clone();
        tokio::spawn(async move {
            loop {
                if runner_client.step().await.is_err() {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
            }
        });

        info!("MTProto bot client [{id}] connected and ready");
        Some((id, client))
    }

    /// Reconnects a single bot client when Telegram drops its TCP socket (`read 0 bytes`).
    pub async fn reconnect_one(&self, client_id: &str) {
        let Some(api_id) = self
            .config
            .telegram_api_id
            .as_deref()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            return;
        };
        let Some(api_hash) = self.config.telegram_api_hash.clone() else {
            return;
        };
        let token = if client_id == "primary" {
            self.config.telegram_bot_token.clone()
        } else if let Some(idx) = client_id
            .strip_prefix("multi_")
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|i| *i >= 1)
        {
            self.config.multi_bot_tokens.get(idx - 1).cloned()
        } else {
            None
        };
        let Some(tok) = token else { return };
        info!("Reconnecting dead MTProto bot client [{client_id}]…");
        if let Some((id, new_client)) = Self::connect_one(client_id.to_string(), api_id, api_hash, tok).await {
            self.clients.write().await.insert(id, new_client);
            self.media_cache.write().await.retain(|(cid, _, _), _| cid != client_id);
        }
    }

    /// Connects primary + all JELLYFIN_MULTI_TOKEN* bots in parallel if empty.
    pub async fn get_clients(&self) -> HashMap<String, Client> {
        {
            let existing = self.clients.read().await;
            if !existing.is_empty() {
                return existing.clone();
            }
        }
        let mut map = HashMap::new();
        let Some(api_id) = self
            .config
            .telegram_api_id
            .as_deref()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            return map;
        };
        let Some(api_hash) = self.config.telegram_api_hash.clone() else {
            return map;
        };

        let mut tasks = Vec::new();
        if let Some(tok) = self.config.telegram_bot_token.clone() {
            tasks.push(tokio::spawn(Self::connect_one(
                "primary".to_string(),
                api_id,
                api_hash.clone(),
                tok,
            )));
        }
        for (i, tok) in self.config.multi_bot_tokens.iter().enumerate() {
            tasks.push(tokio::spawn(Self::connect_one(
                format!("multi_{}", i + 1),
                api_id,
                api_hash.clone(),
                tok.clone(),
            )));
        }

        for handle in tasks {
            if let Ok(Some((id, client))) = handle.await {
                map.insert(id, client);
            }
        }
        info!(
            "MTProto multi-bot pool ready: {} client(s) connected",
            map.len()
        );
        if !map.is_empty() {
            *self.clients.write().await = map.clone();
        }
        map
    }

    /// Resolves (and caches) a bot's Media handle and exact file size for (chat_id, message_id).
    async fn resolve_media(
        client_id: &str,
        client: &Client,
        chat_id: i64,
        message_id: i64,
        media_cache: &Arc<tokio::sync::RwLock<HashMap<MediaCacheKey, MediaCacheVal>>>,
    ) -> Option<(grammers_client::types::Media, u64)> {
        let meta_key = (client_id.to_string(), chat_id, message_id);
        if let Some(hit) = media_cache.read().await.get(&meta_key).cloned() {
            return Some(hit);
        }

        let username = std::env::var("TELEGRAM_CHANNEL_USERNAME")
            .unwrap_or_else(|_| "jellyfinx".to_string());
        let username = username.trim().trim_start_matches('@');

        let chat = match client.resolve_username(username).await {
            Ok(Some(c)) => c,
            Ok(None) => {
                warn!("resolve_username({username}) returned None on [{client_id}]");
                return None;
            }
            Err(err) => {
                warn!("resolve_username({username}) failed on [{client_id}]: {err}");
                return None;
            }
        };

        let messages = match client.get_messages_by_id(&chat, &[message_id as i32]).await {
            Ok(m) => m,
            Err(err) => {
                warn!("get_messages_by_id failed on [{client_id}]: {err}");
                return None;
            }
        };

        let Some(Some(msg)) = messages.into_iter().next() else {
            return None;
        };
        let media = msg.media()?;
        let size = match &media {
            grammers_client::types::Media::Document(doc) => doc.size() as u64,
            _ => 0,
        };

        media_cache
            .write()
            .await
            .insert(meta_key, (media.clone(), size));
        Some((media, size))
    }

    /// Fetches a single 512 KiB chunk from cache or via a least-loaded bot with failover.
    async fn fetch_single_chunk(
        clients: Arc<HashMap<String, Client>>,
        media_cache: Arc<tokio::sync::RwLock<HashMap<MediaCacheKey, MediaCacheVal>>>,
        pool: BotPool,
        cache: ChunkCache,
        chat_id: i64,
        message_id: i64,
        chunk_idx: u64,
    ) -> Option<Vec<u8>> {
        let cache_key = (chat_id, message_id, chunk_idx);
        if let Some(hit) = cache.get(&cache_key) {
            return Some(hit);
        }

        let mut bot_ids: Vec<String> = clients.keys().cloned().collect();
        bot_ids.sort();
        let mut tried: std::collections::HashSet<String> = std::collections::HashSet::new();

        for attempt in 0..6 {
            let client_id = pool
                .acquire()
                .filter(|id| !tried.contains(id))
                .or_else(|| {
                    bot_ids
                        .iter()
                        .find(|id| !tried.contains(*id))
                        .cloned()
                })
                .or_else(|| {
                    let idx = attempt % bot_ids.len().max(1);
                    bot_ids.get(idx).cloned()
                })?;
            tried.insert(client_id.clone());
            let Some(client) = clients.get(&client_id).cloned() else {
                pool.release(&client_id);
                continue;
            };

            let resolved = tokio::time::timeout(
                std::time::Duration::from_secs(8),
                Self::resolve_media(&client_id, &client, chat_id, message_id, &media_cache),
            )
            .await
            .ok()
            .flatten();
            let Some((media, _)) = resolved else {
                pool.release(&client_id);
                warn!("resolve_media timeout/miss on [{client_id}] (attempt {})", attempt + 1);
                continue;
            };

            let downloadable = Downloadable::Media(media);
            let mut download = client
                .iter_download(&downloadable)
                .chunk_size(CHUNK_SIZE as i32)
                .skip_chunks(chunk_idx as i32);

            let res = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                download.next(),
            )
            .await;
            pool.release(&client_id);

            match res {
                Ok(Ok(Some(bytes))) => {
                    cache.insert(cache_key, bytes.clone());
                    return Some(bytes);
                }
                Ok(Ok(None)) => return None, // EOF
                Ok(Err(err)) => {
                    pool.mark_flood_wait(&client_id, 15);
                    warn!(
                        "Chunk {chunk_idx} attempt {} failed on [{client_id}]: {err} (cooling down 15s, failing over)",
                        attempt + 1
                    );
                }
                Err(_) => {
                    pool.mark_flood_wait(&client_id, 15);
                    warn!(
                        "Chunk {chunk_idx} attempt {} timed out (10s) on [{client_id}] (cooling down 15s, failing over)",
                        attempt + 1
                    );
                }
            }
        }
        None
    }

    fn detect_mime_type(media: &grammers_client::types::Media) -> &'static str {
    if let grammers_client::types::Media::Document(doc) = media {
        let m = doc.mime_type().unwrap_or("").to_ascii_lowercase();
        let n = doc.name().to_ascii_lowercase();
        if m.contains("mp4") || n.ends_with(".mp4") || n.ends_with(".m4v") {
            return "video/mp4";
        }
        if m.contains("webm") || n.ends_with(".webm") {
            return "video/webm";
        }
        if m.contains("avi") || n.ends_with(".avi") {
            return "video/x-msvideo";
        }
        if m.contains("quicktime") || n.ends_with(".mov") {
            return "video/quicktime";
        }
    }
    "video/x-matroska"
}

    /// Streams raw video bytes using parallel multi-bot chunk striping and HTTP 206 ranges.
    pub async fn stream_video(
        &self,
        chat_id: i64,
        message_id: i64,
        range_header: Option<&str>,
        pool: &BotPool,
        cache: &ChunkCache,
    ) -> Response {
        let clients_ref = self.get_clients().await;
        if clients_ref.is_empty() {
            return (StatusCode::SERVICE_UNAVAILABLE, "MTProto pool unavailable").into_response();
        }
        let clients_arc = Arc::new(clients_ref.clone());

        // Resolve initial file size using any available bot (cached after first hit)
        let first_cid = pool
            .acquire()
            .or_else(|| clients_arc.keys().next().cloned())
            .unwrap_or_else(|| "primary".to_string());
        let first_client = match clients_arc
            .get(&first_cid)
            .or_else(|| clients_arc.values().next())
        {
            Some(c) => c.clone(),
            None => {
                pool.release(&first_cid);
                return (StatusCode::SERVICE_UNAVAILABLE, "No MTProto client").into_response();
            }
        };

        let resolved =
            Self::resolve_media(&first_cid, &first_client, chat_id, message_id, &self.media_cache)
                .await;
        pool.release(&first_cid);

        let Some((media, total_size)) = resolved else {
            return self.proxy_to_user_sidecar(chat_id, message_id, range_header).await;
        };
        let mime_type = Self::detect_mime_type(&media);

        // Telegram bot tokens cannot stream files > 2 GB — route directly to USER_SESSION_STRING sidecar
        if total_size > 2_000_000_000 {
            info!("Routing >2GB file ({total_size} bytes) to USER_SESSION_STRING sidecar");
            return self.proxy_to_user_sidecar(chat_id, message_id, range_header).await;
        }

        let (status, start, end, content_range) = match (range_header, total_size) {
            (Some(hdr), size) if size > 0 => match parse_range(hdr, size) {
                Ok(r) => (
                    StatusCode::PARTIAL_CONTENT,
                    r.start,
                    r.end,
                    Some(r.content_range_header(size)),
                ),
                Err(RangeError::NotSatisfiable) => {
                    let mut resp = Response::new(Body::empty());
                    *resp.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
                    if let Ok(val) = HeaderValue::from_str(&format!("bytes */{size}")) {
                        resp.headers_mut().insert(header::CONTENT_RANGE, val);
                    }
                    return resp;
                }
            },
            (_, size) if size > 0 => (StatusCode::OK, 0, size - 1, None),
            _ => (StatusCode::OK, 0, u64::MAX, None),
        };

        let total_needed = if total_size > 0 {
            Some(end.saturating_sub(start) + 1)
        } else {
            None
        };
        let start_chunk = start / CHUNK_SIZE;
        let end_chunk = if total_size > 0 {
            end / CHUNK_SIZE
        } else {
            u64::MAX
        };
        let skip_leading = (start % CHUNK_SIZE) as usize;

        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, Infallible>>(32);
        let pool_clone = pool.clone();
        let cache_clone = cache.clone();
        let media_cache_clone = Arc::clone(&self.media_cache);

        // Sliding window of up to STRIPE_WINDOW parallel chunk fetches across all bots
        tokio::spawn(async move {
            let mut next_to_spawn = start_chunk;
            let mut inflight: VecDeque<(u64, tokio::task::JoinHandle<Option<Vec<u8>>>)> =
                VecDeque::new();
            let mut emitted: u64 = 0;

            let spawn_more = |next: &mut u64,
                              q: &mut VecDeque<(u64, tokio::task::JoinHandle<Option<Vec<u8>>>)>| {
                while q.len() < STRIPE_WINDOW && *next <= end_chunk {
                    let idx = *next;
                    *next += 1;
                    let h = tokio::spawn(Self::fetch_single_chunk(
                        Arc::clone(&clients_arc),
                        Arc::clone(&media_cache_clone),
                        pool_clone.clone(),
                        cache_clone.clone(),
                        chat_id,
                        message_id,
                        idx,
                    ));
                    q.push_back((idx, h));
                }
            };

            spawn_more(&mut next_to_spawn, &mut inflight);

            while let Some((chunk_idx, handle)) = inflight.pop_front() {
                if let Some(needed) = total_needed {
                    if emitted >= needed {
                        break;
                    }
                }

                // Immediately refill the parallel window as soon as we pop the head chunk
                spawn_more(&mut next_to_spawn, &mut inflight);

                let Ok(Some(chunk_bytes)) = handle.await else {
                    break;
                };

                let mut slice = chunk_bytes.as_slice();
                if chunk_idx == start_chunk && skip_leading > 0 {
                    if skip_leading >= slice.len() {
                        continue;
                    }
                    slice = &slice[skip_leading..];
                }

                if let Some(needed) = total_needed {
                    let remaining = needed.saturating_sub(emitted) as usize;
                    if slice.len() > remaining {
                        slice = &slice[..remaining];
                    }
                }

                emitted += slice.len() as u64;
                if tx.send(Ok(slice.to_vec())).await.is_err() {
                    // Client disconnected (e.g., user scrubbed/seeked) — abort remaining tasks
                    for (_, h) in inflight {
                        h.abort();
                    }
                    break;
                }
            }
        });

        let stream = futures_util::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|item| (item, rx))
        });

        let mut resp = Response::new(Body::from_stream(stream));
        *resp.status_mut() = status;
        let headers = resp.headers_mut();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime_type));
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-transform"));
        if let Some(len) = total_needed {
            if let Ok(val) = HeaderValue::from_str(&len.to_string()) {
                headers.insert(header::CONTENT_LENGTH, val);
            }
        }
        if let Some(cr) = content_range {
            if let Ok(val) = HeaderValue::from_str(&cr) {
                headers.insert(header::CONTENT_RANGE, val);
            }
        }
        resp
    }

    /// Proxies HTTP Range requests to the internal Python/Pyrogram USER_SESSION_STRING sidecar
    /// on 127.0.0.1:9099 for > 2 GB files or when bot tokens cannot fetch the message.
    async fn proxy_to_user_sidecar(
        &self,
        chat_id: i64,
        message_id: i64,
        range_header: Option<&str>,
    ) -> Response {
        let url = format!("http://127.0.0.1:9099/stream/{chat_id}/{message_id}");
        let http = reqwest::Client::new();
        let mut req = http.get(&url);
        if let Some(hdr) = range_header {
            req = req.header(header::RANGE, hdr);
        }
        let Ok(upstream) = req.send().await else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "User session sidecar unavailable (set USER_SESSION_STRING)",
            )
                .into_response();
        };
        let status = StatusCode::from_u16(upstream.status().as_u16())
            .unwrap_or(StatusCode::BAD_GATEWAY);
        let up_headers = upstream.headers().clone();
        let byte_stream = futures_util::stream::unfold(upstream, |mut resp| async move {
            match resp.chunk().await {
                Ok(Some(chunk)) => Some((Ok::<_, std::convert::Infallible>(chunk), resp)),
                _ => None,
            }
        });
        let mut resp = Response::new(Body::from_stream(byte_stream));
        *resp.status_mut() = status;
        let headers = resp.headers_mut();
        for key in [
            header::CONTENT_TYPE,
            header::CONTENT_LENGTH,
            header::CONTENT_RANGE,
            header::ACCEPT_RANGES,
        ] {
            if let Some(val) = up_headers.get(&key) {
                headers.insert(key, val.clone());
            }
        }
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-transform"));
        resp
    }
}
