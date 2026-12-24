use crate::config::AppConfig;
use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use grammers_client::types::Downloadable;
use grammers_client::{Client, Config as GrammersConfig, InitParams};
use grammers_session::Session;
use std::convert::Infallible;
use std::sync::Arc;
use tokio::sync::OnceCell;
use tracing::{info, warn};

/// Lazily-initialized Telegram MTProto bot client for zero-disk chunk streaming.
/// Handles files up to 2 GB via bot token without downloading full files to disk.
#[derive(Clone)]
pub struct MtprotoStreamer {
    client: Arc<OnceCell<Option<Client>>>,
    config: Arc<AppConfig>,
}

impl MtprotoStreamer {
    pub fn new(config: Arc<AppConfig>) -> Self {
        Self {
            client: Arc::new(OnceCell::new()),
            config,
        }
    }

    /// Returns a connected, authorized MTProto bot client (or None if credentials are missing/invalid).
    pub async fn get_client(&self) -> Option<Client> {
        let cell = self
            .client
            .get_or_init(|| async {
                let api_id: i32 = self
                    .config
                    .telegram_api_id
                    .as_deref()?
                    .parse()
                    .ok()?;
                let api_hash = self.config.telegram_api_hash.clone()?;
                let bot_token = self.config.telegram_bot_token.clone()?;

                info!("Connecting grammers MTProto client...");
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
                        warn!("MTProto connect failed: {err}");
                        return None;
                    }
                };

                if let Err(err) = client.bot_sign_in(&bot_token).await {
                    warn!("MTProto bot_sign_in failed: {err}");
                    return None;
                }

                // Drive the MTProto network runner in the background
                let runner_client = client.clone();
                tokio::spawn(async move {
                    let _ = runner_client.step().await;
                });

                info!("MTProto bot client connected and ready for streaming");
                Some(client)
            })
            .await;

        cell.clone()
    }

    /// Streams raw video bytes directly from Telegram MTProto to HTTP client with zero disk writes.
    pub async fn stream_video(&self, chat_id: i64, message_id: i64) -> Response {
        let Some(client) = self.get_client().await else {
            return (StatusCode::SERVICE_UNAVAILABLE, "MTProto client unavailable").into_response();
        };

        // Resolve public channel username (bots cannot call getDialogs over MTProto)
        let username = std::env::var("TELEGRAM_CHANNEL_USERNAME")
            .unwrap_or_else(|_| "jellyfinx".to_string());
        let username = username.trim().trim_start_matches('@');

        let target_chat = match client.resolve_username(username).await {
            Ok(Some(chat)) => Some(chat),
            Ok(None) => None,
            Err(err) => {
                warn!("resolve_username({username}) failed: {err}");
                None
            }
        };

        let Some(chat) = target_chat else {
            return (StatusCode::NOT_FOUND, "Channel not found via resolve_username").into_response();
        };

        let messages = match client.get_messages_by_id(&chat, &[message_id as i32]).await {
            Ok(m) => m,
            Err(err) => {
                warn!("get_messages_by_id failed: {err}");
                return (StatusCode::BAD_GATEWAY, "Failed to fetch Telegram message").into_response();
            }
        };

        let Some(Some(msg)) = messages.into_iter().next() else {
            return (StatusCode::NOT_FOUND, "Message not found").into_response();
        };

        let Some(media) = msg.media() else {
            return (StatusCode::NOT_FOUND, "Message has no media").into_response();
        };

        // Use Telegram's max 512 KiB MTProto chunk size + 64-chunk read-ahead buffer
        // Cuts round-trips by 4x compared to the default 128 KiB chunk size.
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, Infallible>>(64);
        tokio::spawn(async move {
            let mut download = client
                .iter_download(&Downloadable::Media(media))
                .chunk_size(512 * 1024);
            while let Ok(Some(chunk)) = download.next().await {
                if tx.send(Ok(chunk)).await.is_err() {
                    break;
                }
            }
        });

        let stream = futures_util::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|item| (item, rx))
        });

        let mut resp = Response::new(Body::from_stream(stream));
        *resp.status_mut() = StatusCode::OK;
        let headers = resp.headers_mut();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("video/x-matroska"));
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-transform"));
        resp
    }
}
