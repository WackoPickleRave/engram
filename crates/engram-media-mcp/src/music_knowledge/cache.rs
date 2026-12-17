use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tracing::debug;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedEntry {
    expires_at_unix: u64,
    value: Value,
}

/// Two-tier TTL cache (bounded in-memory map + optional atomic JSON disk cache)
/// so repeated MusicBrainz / ListenBrainz / Last.fm lookups are instant and polite.
pub struct MusicCache {
    memory: Mutex<HashMap<String, CachedEntry>>,
    max_memory_entries: usize,
    disk_dir: Option<PathBuf>,
}

impl MusicCache {
    pub fn new(disk_dir: Option<PathBuf>, max_memory_entries: usize) -> Self {
        Self {
            memory: Mutex::new(HashMap::new()),
            max_memory_entries: max_memory_entries.max(32),
            disk_dir,
        }
    }

    pub fn in_memory_only() -> Self {
        Self::new(None, 256)
    }

    fn now_unix() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    fn key_hash(key: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(key.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    fn disk_path(&self, key: &str) -> Option<PathBuf> {
        let dir = self.disk_dir.as_ref()?;
        Some(dir.join(format!("{}.json", Self::key_hash(key))))
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        let now = Self::now_unix();
        {
            let mut guard = self.memory.lock().unwrap();
            if let Some(entry) = guard.get(key) {
                if entry.expires_at_unix > now {
                    return Some(entry.value.clone());
                }
                guard.remove(key);
            }
        }

        let path = self.disk_path(key)?;
        let bytes = std::fs::read(&path).ok()?;
        let entry: CachedEntry = serde_json::from_slice(&bytes).ok()?;
        if entry.expires_at_unix <= now {
            let _ = std::fs::remove_file(&path);
            return None;
        }

        self.insert_memory(key.to_string(), entry.clone());
        Some(entry.value)
    }

    pub fn set(&self, key: &str, value: Value, ttl: Duration) {
        let expires_at_unix = Self::now_unix().saturating_add(ttl.as_secs().max(1));
        let entry = CachedEntry {
            expires_at_unix,
            value,
        };
        self.insert_memory(key.to_string(), entry.clone());

        if let Some(path) = self.disk_path(key) {
            if let Err(err) = write_entry_atomic(&path, &entry) {
                debug!("Failed to persist music knowledge cache entry {:?}: {err}", path);
            }
        }
    }

    fn insert_memory(&self, key: String, entry: CachedEntry) {
        let mut guard = self.memory.lock().unwrap();
        if guard.len() >= self.max_memory_entries && !guard.contains_key(&key) {
            let now = Self::now_unix();
            guard.retain(|_, v| v.expires_at_unix > now);
            if guard.len() >= self.max_memory_entries {
                if let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.expires_at_unix)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest_key);
                }
            }
        }
        guard.insert(key, entry);
    }
}

fn write_entry_atomic(path: &Path, entry: &CachedEntry) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec(entry)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    std::fs::write(&tmp, &bytes)?;
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}
