use crate::config::AppConfig;
use grammers_client::{Client, Config as GrammersConfig, InitParams};
use grammers_session::Session;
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
}
