use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct PoolClient {
    pub id: String,
    pub token: String,
    pub active_streams: usize,
    pub cooldown_until: Option<Instant>,
}

/// Multi-bot MTProto failover pool mirroring apex/apex_stream/pool.py.
/// Enforces per-client concurrency limits and Telegram FloodWait cooldowns.
#[derive(Clone)]
pub struct BotPool {
    inner: Arc<Mutex<Vec<PoolClient>>>,
    max_per_client: usize,
}

impl BotPool {
    pub fn new(primary: Option<String>, multi_tokens: Vec<String>, max_per_client: usize) -> Self {
        let mut clients = Vec::new();
        if let Some(tok) = primary {
            clients.push(PoolClient {
                id: "primary".to_string(),
                token: tok,
                active_streams: 0,
                cooldown_until: None,
            });
        }
        for (i, tok) in multi_tokens.into_iter().enumerate() {
            clients.push(PoolClient {
                id: format!("multi_{}", i + 1),
                token: tok,
                active_streams: 0,
                cooldown_until: None,
            });
        }
        Self {
            inner: Arc::new(Mutex::new(clients)),
            max_per_client: max_per_client.max(1),
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().expect("pool lock").len()
    }

    /// Selects the least-loaded client that is not in FloodWait cooldown.
    pub fn acquire(&self) -> Option<String> {
        let now = Instant::now();
        let mut clients = self.inner.lock().expect("pool lock");
        let chosen = clients
            .iter_mut()
            .filter(|c| {
                c.active_streams < self.max_per_client
                    && c.cooldown_until.map(|until| now >= until).unwrap_or(true)
            })
            .min_by_key(|c| c.active_streams)?;
        chosen.active_streams += 1;
        Some(chosen.id.clone())
    }

    pub fn release(&self, client_id: &str) {
        let mut clients = self.inner.lock().expect("pool lock");
        if let Some(c) = clients.iter_mut().find(|c| c.id == client_id) {
            c.active_streams = c.active_streams.saturating_sub(1);
        }
    }

    /// Places a client in FloodWait cooldown so failover picks another bot.
    #[allow(dead_code)]
    pub fn mark_flood_wait(&self, client_id: &str, seconds: u64) {
        let mut clients = self.inner.lock().expect("pool lock");
        if let Some(c) = clients.iter_mut().find(|c| c.id == client_id) {
            c.cooldown_until = Some(Instant::now() + Duration::from_secs(seconds.max(1)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquires_and_fails_over_on_flood_wait() {
        let pool = BotPool::new(Some("tok0".into()), vec!["tok1".into()], 2);
        let c1 = pool.acquire().unwrap();
        assert_eq!(c1, "primary");
        pool.mark_flood_wait(&c1, 60);
        pool.release(&c1);
        // Should skip primary while in cooldown
        assert_eq!(pool.acquire().as_deref(), Some("multi_1"));
    }
}
