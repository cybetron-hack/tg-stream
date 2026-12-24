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
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use tokio::sync::OnceCell;
use tracing::{info, warn};

const CHUNK_SIZE: u64 = 512 * 1024; // 512 KiB (Telegram MTProto max chunk size)

type MediaCacheKey = (String, i64, i64); // (client_id, chat_id, message_id)
type MediaCacheVal = (grammers_client::types::Media, u64);

/// Lazily-initialized multi-bot Telegram MTProto client pool for zero-disk
/// chunk streaming with HTTP 206 Partial Content, LRU cache, and failover.
#[derive(Clone)]
pub struct MtprotoStreamer {
    clients: Arc<OnceCell<HashMap<String, Client>>>,
    media_cache: Arc<tokio::sync::RwLock<HashMap<MediaCacheKey, MediaCacheVal>>>,
    config: Arc<AppConfig>,
}

impl MtprotoStreamer {
    pub fn new(config: Arc<AppConfig>) -> Self {
        Self {
            clients: Arc::new(OnceCell::new()),
            media_cache: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            config,
        }
    }

    async fn connect_one(id: String, api_id: i32, api_hash: String, bot_token: String) -> Option<(String, Client)> {
        info!("Connecting grammers MTProto client [{id}]...");
        let client = match Client::connect(GrammersConfig {
            session: Session::new(),
            api_id,
            api_hash,
            params: InitParams::default(),
        })
        .await
        {
            Ok(c) => c,
            Err(err) => {
                warn!("MTProto [{id}] connect failed: {err}");
                return None;
            }
        };

        if let Err(err) = client.bot_sign_in(&bot_token).await {
            warn!("MTProto [{id}] bot_sign_in failed: {err}");
            return None;
        }

        // Drive the MTProto network runner in the background
        let runner_client = client.clone();
        tokio::spawn(async move {
            let _ = runner_client.step().await;
        });

        info!("MTProto bot client [{id}] connected and ready");
        Some((id, client))
    }

    /// Connects primary + all JELLYFIN_MULTI_TOKEN* bots in parallel once.
    pub async fn get_clients(&self) -> &HashMap<String, Client> {
        self.clients
            .get_or_init(|| async {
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
                info!("MTProto multi-bot pool ready: {} client(s) connected", map.len());
                map
            })
            .await
    }

    /// Streams raw video bytes directly from Telegram MTProto with:
    /// - HTTP 206 Partial Content + Content-Length + Content-Range
    /// - Multi-bot least-loaded selection & failover
    /// - Bounded LRU chunk cache (0 ms hits on seek/probe)
    /// - 512 KiB chunks + 64-chunk read-ahead buffer
    pub async fn stream_video(
        &self,
        chat_id: i64,
        message_id: i64,
        range_header: Option<&str>,
        pool: &BotPool,
        cache: &ChunkCache,
    ) -> Response {
        let clients = self.get_clients().await;
        if clients.is_empty() {
            return (StatusCode::SERVICE_UNAVAILABLE, "MTProto pool unavailable").into_response();
        }

        let Some(client_id) = pool.acquire() else {
            return (StatusCode::SERVICE_UNAVAILABLE, "All bots busy").into_response();
        };

        let client = match clients.get(&client_id).or_else(|| clients.values().next()) {
            Some(c) => c.clone(),
            None => {
                pool.release(&client_id);
                return (StatusCode::SERVICE_UNAVAILABLE, "MTProto client missing").into_response();
            }
        };

        // Fast path: check cached (Media, total_size) so Range probes skip MTProto RPCs
        let meta_key = (client_id.clone(), chat_id, message_id);
        let cached_media = {
            let guard = self.media_cache.read().await;
            guard.get(&meta_key).cloned()
        };

        let (media, total_size) = if let Some(hit) = cached_media {
            hit
        } else {
            // Resolve public channel username (bots cannot call getDialogs over MTProto)
            let username = std::env::var("TELEGRAM_CHANNEL_USERNAME")
                .unwrap_or_else(|_| "jellyfinx".to_string());
            let username = username.trim().trim_start_matches('@');

            let target_chat = match client.resolve_username(username).await {
                Ok(Some(chat)) => Some(chat),
                Ok(None) => None,
                Err(err) => {
                    warn!("resolve_username({username}) failed on [{client_id}]: {err}");
                    None
                }
            };

            let Some(chat) = target_chat else {
                pool.release(&client_id);
                return (StatusCode::NOT_FOUND, "Channel not found via resolve_username").into_response();
            };

            let messages = match client.get_messages_by_id(&chat, &[message_id as i32]).await {
                Ok(m) => m,
                Err(err) => {
                    warn!("get_messages_by_id failed on [{client_id}]: {err}");
                    pool.release(&client_id);
                    return (StatusCode::BAD_GATEWAY, "Failed to fetch Telegram message").into_response();
                }
            };

            let Some(Some(msg)) = messages.into_iter().next() else {
                pool.release(&client_id);
                return (StatusCode::NOT_FOUND, "Message not found").into_response();
            };

            let Some(media) = msg.media() else {
                pool.release(&client_id);
                return (StatusCode::NOT_FOUND, "Message has no media").into_response();
            };

            let size = match &media {
                grammers_client::types::Media::Document(doc) => doc.size() as u64,
                _ => 0,
            };

            let mut guard = self.media_cache.write().await;
            guard.insert(meta_key, (media.clone(), size));
            (media, size)
        };
        let downloadable = Downloadable::Media(media);

        let (status, start, end, content_range) = match (range_header, total_size) {
            (Some(hdr), size) if size > 0 => match parse_range(hdr, size) {
                Ok(r) => (
                    StatusCode::PARTIAL_CONTENT,
                    r.start,
                    r.end,
                    Some(r.content_range_header(size)),
                ),
                Err(RangeError::NotSatisfiable) => {
                    pool.release(&client_id);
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
        let skip_leading = (start % CHUNK_SIZE) as usize;

        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, Infallible>>(64);
        let pool_guard = pool.clone();
        let cache_clone = cache.clone();
        let cid = client_id.clone();

        tokio::spawn(async move {
            let mut download = client
                .iter_download(&downloadable)
                .chunk_size(CHUNK_SIZE as i32)
                .skip_chunks(start_chunk as i32);

            let mut chunk_idx = start_chunk;
            let mut emitted: u64 = 0;

            loop {
                if let Some(needed) = total_needed {
                    if emitted >= needed {
                        break;
                    }
                }

                let cache_key = (chat_id, message_id, chunk_idx);
                let chunk_bytes = if let Some(hit) = cache_clone.get(&cache_key) {
                    hit
                } else {
                    match download.next().await {
                        Ok(Some(bytes)) => {
                            cache_clone.insert(cache_key, bytes.clone());
                            bytes
                        }
                        _ => break,
                    }
                };

                let mut slice = chunk_bytes.as_slice();
                if chunk_idx == start_chunk && skip_leading > 0 {
                    if skip_leading >= slice.len() {
                        chunk_idx += 1;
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
                chunk_idx += 1;

                if tx.send(Ok(slice.to_vec())).await.is_err() {
                    break;
                }
            }

            pool_guard.release(&cid);
        });

        let stream = futures_util::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|item| (item, rx))
        });

        let mut resp = Response::new(Body::from_stream(stream));
        *resp.status_mut() = status;
        let headers = resp.headers_mut();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("video/x-matroska"));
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
}
