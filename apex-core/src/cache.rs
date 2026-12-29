use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

pub type ChunkKey = (i64, i64, u64); // (chat_id, message_id, chunk_index)

struct CacheInner {
    map: HashMap<ChunkKey, Vec<u8>>,
    order: VecDeque<ChunkKey>,
    used_bytes: usize,
    max_bytes: usize,
}

/// Bounded FIFO/LRU-style byte-budget chunk cache mirroring apex/apex_stream/cache.py.
/// Prevents OOM on memory-constrained hosts like Render's 512 MB tier.
#[derive(Clone)]
pub struct ChunkCache {
    inner: Arc<Mutex<CacheInner>>,
}

impl ChunkCache {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(CacheInner {
                map: HashMap::new(),
                order: VecDeque::new(),
                used_bytes: 0,
                max_bytes,
            })),
        }
    }

    #[allow(dead_code)]
    pub fn get(&self, key: &ChunkKey) -> Option<Vec<u8>> {
        let inner = self.inner.lock().expect("cache lock");
        inner.map.get(key).cloned()
    }

    #[allow(dead_code)]
    pub fn insert(&self, key: ChunkKey, data: Vec<u8>) {
        let mut inner = self.inner.lock().expect("cache lock");
        if data.len() > inner.max_bytes {
            return;
        }
        if let Some(old) = inner.map.remove(&key) {
            inner.used_bytes = inner.used_bytes.saturating_sub(old.len());
            inner.order.retain(|k| k != &key);
        }
        while inner.used_bytes + data.len() > inner.max_bytes {
            if let Some(oldest_key) = inner.order.pop_front() {
                if let Some(removed) = inner.map.remove(&oldest_key) {
                    inner.used_bytes = inner.used_bytes.saturating_sub(removed.len());
                }
            } else {
                break;
            }
        }
        inner.used_bytes += data.len();
        inner.order.push_back(key);
        inner.map.insert(key, data);
    }

    pub fn used_bytes(&self) -> usize {
        self.inner.lock().expect("cache lock").used_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_oldest_when_over_budget() {
        let cache = ChunkCache::new(10);
        cache.insert((1, 1, 0), vec![0; 6]);
        cache.insert((1, 1, 1), vec![1; 6]);
        assert!(cache.get(&(1, 1, 0)).is_none());
        assert!(cache.get(&(1, 1, 1)).is_some());
        assert_eq!(cache.used_bytes(), 6);
    }
}
