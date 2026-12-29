use apex_core::{cache, pool, ranges};

use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use futures_util::stream;
use grammers_client::{types::Downloadable, Client, Config};
use grammers_session::Session;
use jni::{
    objects::{JClass, JString},
    sys::{jboolean, jint, JNI_FALSE, JNI_TRUE},
    JNIEnv,
};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tokio::sync::{oneshot, RwLock};

const CHUNK_SIZE: u64 = 512 * 1024; // 512 KiB aligned MTProto chunks

static RUNNING: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_TX: Mutex<Option<oneshot::Sender<()>>> = Mutex::new(None);

type MediaCacheKey = (String, i64, i64);
type MediaCacheVal = (grammers_client::types::Media, u64);

#[derive(Clone)]
struct LocalState {
    channel: String,
    pool: pool::BotPool,
    cache: cache::ChunkCache,
    clients: Arc<RwLock<HashMap<String, Client>>>,
    media_cache: Arc<RwLock<HashMap<MediaCacheKey, MediaCacheVal>>>,
}

fn get_string(env: &mut JNIEnv, input: JString) -> String {
    env.get_string(&input)
        .map(|s| s.into())
        .unwrap_or_default()
}

async fn ping(State(state): State<LocalState>) -> impl IntoResponse {
    let connected = state.clients.read().await.len();
    let status = if connected > 0 { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    (
        status,
        Json(json!({
            "status": if connected > 0 { "ok" } else { "degraded" },
            "service": "apex-android",
            "alive": true,
            "bots_connected": connected
        })),
    )
}

async fn resolve_media(
    client_id: &str,
    client: &Client,
    channel: &str,
    chat_id: i64,
    message_id: i64,
    media_cache: &Arc<RwLock<HashMap<MediaCacheKey, MediaCacheVal>>>,
) -> Option<MediaCacheVal> {
    let key = (client_id.to_string(), chat_id, message_id);
    if let Some(hit) = media_cache.read().await.get(&key).cloned() {
        return Some(hit);
    }
    let chat = client.resolve_username(channel).await.ok()??;
    let msgs = client.get_messages_by_id(&chat, &[message_id as i32]).await.ok()?;
    let msg = msgs.into_iter().flatten().next()?;
    let media = msg.media()?;
    let size = match &media {
        grammers_client::types::Media::Document(doc) => doc.size() as u64,
        _ => return None,
    };
    media_cache.write().await.insert(key, (media.clone(), size));
    Some((media, size))
}

async fn fetch_chunk(
    state: &LocalState,
    chat_id: i64,
    message_id: i64,
    chunk_idx: u64,
) -> Option<Vec<u8>> {
    let cache_key = (chat_id, message_id, chunk_idx);
    if let Some(hit) = state.cache.get(&cache_key) {
        return Some(hit);
    }
    let clients = state.clients.read().await.clone();
    if clients.is_empty() {
        return None;
    }
    let mut bot_ids: Vec<String> = clients.keys().cloned().collect();
    bot_ids.sort();
    let mut tried = HashSet::new();

    for attempt in 0..bot_ids.len().max(1).min(4) {
        let client_id = state
            .pool
            .acquire()
            .filter(|id| !tried.contains(id))
            .or_else(|| bot_ids.iter().find(|id| !tried.contains(*id)).cloned())
            .or_else(|| bot_ids.get(attempt % bot_ids.len()).cloned())?;
        tried.insert(client_id.clone());
        let Some(client) = clients.get(&client_id).cloned() else {
            state.pool.release(&client_id);
            continue;
        };
        let resolved = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            resolve_media(
                &client_id,
                &client,
                &state.channel,
                chat_id,
                message_id,
                &state.media_cache,
            ),
        )
        .await
        .ok()
        .flatten();
        let Some((media, _)) = resolved else {
            state.pool.release(&client_id);
            continue;
        };
        let downloadable = Downloadable::Media(media);
        let mut download = client
            .iter_download(&downloadable)
            .chunk_size(CHUNK_SIZE as i32)
            .skip_chunks(chunk_idx as i32);
        let res = tokio::time::timeout(std::time::Duration::from_secs(10), download.next()).await;
        state.pool.release(&client_id);
        match res {
            Ok(Ok(Some(bytes))) => {
                state.cache.insert(cache_key, bytes.clone());
                return Some(bytes);
            }
            Ok(Ok(None)) => return None,
            _ => {
                state.pool.mark_flood_wait(&client_id, 15);
            }
        }
    }
    None
}

async fn stream_local(
    State(state): State<LocalState>,
    headers: HeaderMap,
    Path((chat_id, message_id)): Path<(i64, i64)>,
) -> Response {
    let clients = state.clients.read().await.clone();
    if clients.is_empty() {
        return (StatusCode::SERVICE_UNAVAILABLE, "Local MTProto pool not connected").into_response();
    }
    let Some((first_id, first_client)) = clients.iter().next().map(|(k, v)| (k.clone(), v.clone())) else {
        return (StatusCode::SERVICE_UNAVAILABLE, "No MTProto client").into_response();
    };
    let Some((media, total_size)) = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        resolve_media(&first_id, &first_client, &state.channel, chat_id, message_id, &state.media_cache),
    )
    .await
    .ok()
    .flatten()
    else {
        return (StatusCode::NOT_FOUND, "Message or media not found").into_response();
    };

    let range_hdr = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let (start, end, status) = match range_hdr {
        Some(h) => match ranges::parse_range(h, total_size) {
            Ok(r) => (r.start, r.end, StatusCode::PARTIAL_CONTENT),
            Err(_) => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{total_size}"))
                    .body(Body::empty())
                    .unwrap();
            }
        },
        None => (0, total_size.saturating_sub(1), StatusCode::OK),
    };
    let length = end.saturating_sub(start) + 1;
    let st = state.clone();

    let byte_stream = stream::unfold((start, end), move |(pos, end_pos)| {
        let st = st.clone();
        async move {
            if pos > end_pos {
                return None;
            }
            let chunk_idx = pos / CHUNK_SIZE;
            let offset_in_chunk = (pos % CHUNK_SIZE) as usize;
            let bytes = fetch_chunk(&st, chat_id, message_id, chunk_idx).await?;
            if offset_in_chunk >= bytes.len() {
                return None;
            }
            let remaining = (end_pos - pos + 1) as usize;
            let take = remaining.min(bytes.len() - offset_in_chunk);
            let slice = bytes[offset_in_chunk..offset_in_chunk + take].to_vec();
            Some((Ok::<_, std::io::Error>(slice), (pos + take as u64, end_pos)))
        }
    });

    let content_type = match &media {
        grammers_client::types::Media::Document(doc) => {
            if let Some(m) = doc.mime_type().filter(|s| !s.trim().is_empty()) {
                m.to_string()
            } else {
                let name = doc.name().to_lowercase();
                if name.ends_with(".mp4") || name.ends_with(".m4v") {
                    "video/mp4".to_string()
                } else if name.ends_with(".webm") {
                    "video/webm".to_string()
                } else if name.ends_with(".avi") {
                    "video/x-msvideo".to_string()
                } else {
                    "video/x-matroska".to_string()
                }
            }
        }
        _ => "video/x-matroska".to_string(),
    };

    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, length.to_string())
        .header(header::CACHE_CONTROL, "no-transform");
    if status == StatusCode::PARTIAL_CONTENT {
        builder = builder.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total_size}"));
    }
    builder.body(Body::from_stream(byte_stream)).unwrap()
}

#[no_mangle]
pub extern "system" fn Java_com_appletv_clone_nativebridge_LocalStreamEngine_nativeStart(
    mut env: JNIEnv,
    _class: JClass,
    port: jint,
    api_id: JString,
    api_hash: JString,
    token_csv: JString,
    channel: JString,
) -> jboolean {
    if RUNNING.load(Ordering::SeqCst) {
        return JNI_TRUE;
    }

    let api_id_num: i32 = match get_string(&mut env, api_id).trim().parse() {
        Ok(v) if v > 0 => v,
        _ => return JNI_FALSE,
    };
    let api_hash = get_string(&mut env, api_hash).trim().to_string();
    let tokens: Vec<String> = get_string(&mut env, token_csv)
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if api_hash.is_empty() || tokens.is_empty() {
        return JNI_FALSE;
    }
    let channel = get_string(&mut env, channel)
        .trim()
        .trim_start_matches('@')
        .to_string();
    let bind_addr = format!("127.0.0.1:{}", port.max(1024));

    let (tx, rx) = oneshot::channel::<()>();
    if let Ok(mut guard) = SHUTDOWN_TX.lock() {
        *guard = Some(tx);
    }

    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(_) => {
                RUNNING.store(false, Ordering::SeqCst);
                return;
            }
        };

        rt.block_on(async move {
            let primary = tokens.first().cloned();
            let extras = if tokens.len() > 1 { tokens[1..].to_vec() } else { Vec::new() };
            let state = LocalState {
                channel,
                pool: pool::BotPool::new(primary, extras, 2),
                cache: cache::ChunkCache::new(24 * 1024 * 1024), // 24 MB mobile budget
                clients: Arc::new(RwLock::new(HashMap::new())),
                media_cache: Arc::new(RwLock::new(HashMap::new())),
            };

            // Connect all bots in the background so /ping responds immediately
            let conn_state = state.clone();
            tokio::spawn(async move {
                for (idx, tok) in tokens.into_iter().enumerate() {
                    let bot_id = if idx == 0 {
                        "primary".to_string()
                    } else {
                        format!("multi_{}", idx)
                    };
                    let session_dir = std::env::var("APEX_SESSION_DIR")
                        .ok()
                        .filter(|s| !s.trim().is_empty());
                    let session_path = session_dir
                        .as_deref()
                        .map(|d| std::path::PathBuf::from(d).join(format!("{bot_id}.session")));
                    let session = match &session_path {
                        Some(p) => Session::load_file_or_create(p).unwrap_or_else(|_| Session::new()),
                        None => Session::new(),
                    };
                    let cfg = Config {
                        session,
                        api_id: api_id_num,
                        api_hash: api_hash.clone(),
                        params: Default::default(),
                    };
                    if let Ok(client) = Client::connect(cfg).await {
                        let authorized = client.is_authorized().await.unwrap_or(false);
                        let ready = if authorized {
                            true
                        } else if client.bot_sign_in(&tok).await.is_ok() {
                            if let Some(ref p) = session_path {
                                let _ = client.session().save_to_file(p);
                            }
                            true
                        } else {
                            false
                        };
                        if ready {
                            let step_client = client.clone();
                            tokio::spawn(async move {
                                loop {
                                    if step_client.step().await.is_err() {
                                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                                    }
                                }
                            });
                            conn_state.clients.write().await.insert(bot_id, client);
                        }
                    }
                }
            });

            let app = Router::new()
                .route("/ping", get(ping))
                .route("/stream/:chat_id/:message_id/video.mp4", get(stream_local))
                .with_state(state);

            let listener = match tokio::net::TcpListener::bind(&bind_addr).await {
                Ok(l) => l,
                Err(_) => {
                    RUNNING.store(false, Ordering::SeqCst);
                    return;
                }
            };

            RUNNING.store(true, Ordering::SeqCst);
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
            RUNNING.store(false, Ordering::SeqCst);
        });
    });

    JNI_TRUE
}

#[no_mangle]
pub extern "system" fn Java_com_appletv_clone_nativebridge_LocalStreamEngine_nativeStop(
    _env: JNIEnv,
    _class: JClass,
) {
    if let Ok(mut guard) = SHUTDOWN_TX.lock() {
        if let Some(tx) = guard.take() {
            let _ = tx.send(());
        }
    }
    RUNNING.store(false, Ordering::SeqCst);
}

#[no_mangle]
pub extern "system" fn Java_com_appletv_clone_nativebridge_LocalStreamEngine_nativeIsRunning(
    _env: JNIEnv,
    _class: JClass,
) -> jboolean {
    if RUNNING.load(Ordering::SeqCst) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}
