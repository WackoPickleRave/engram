use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tracing::warn;
use url::Url;
use uuid::Uuid;

use crate::config::atomic_write_file;

pub const MAX_MESSENGER_NAME_LEN: usize = 80;
pub const MAX_MESSENGER_URL_LEN: usize = 512;
pub const MAX_MESSENGER_NOTE_LEN: usize = 500;
const MESSENGERS_FILE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MessengerEntry {
    pub id: String,
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub note: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MessengerInput {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MessengersFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    entries: Vec<MessengerEntry>,
}

fn default_version() -> u32 {
    MESSENGERS_FILE_VERSION
}

impl Default for MessengersFile {
    fn default() -> Self {
        Self {
            version: MESSENGERS_FILE_VERSION,
            entries: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessengerError {
    InvalidId,
    InvalidName,
    InvalidUrl,
    InvalidNote,
    DuplicateUrl,
    NotFound,
    WriteFailed(String),
}

impl MessengerError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidId => "invalid_id",
            Self::InvalidName => "invalid_name",
            Self::InvalidUrl => "invalid_url",
            Self::InvalidNote => "invalid_note",
            Self::DuplicateUrl => "duplicate",
            Self::NotFound => "not_found",
            Self::WriteFailed(_) => "write_failed",
        }
    }
}

pub fn valid_messenger_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn normalize_messenger_url(raw: &str) -> Result<String, MessengerError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_MESSENGER_URL_LEN
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(MessengerError::InvalidUrl);
    }

    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };

    let parsed = Url::parse(&candidate).map_err(|_| MessengerError::InvalidUrl)?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(MessengerError::InvalidUrl);
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(MessengerError::InvalidUrl);
    }
    let Some(host) = parsed.host_str() else {
        return Err(MessengerError::InvalidUrl);
    };
    if host.is_empty() {
        return Err(MessengerError::InvalidUrl);
    }

    // Normalize bare root trailing slash for display and duplicate detection.
    let mut normalized = parsed.to_string();
    if parsed.path() == "/" && parsed.query().is_none() && parsed.fragment().is_none() {
        normalized = normalized.trim_end_matches('/').to_string();
    }
    if normalized.chars().count() > MAX_MESSENGER_URL_LEN {
        return Err(MessengerError::InvalidUrl);
    }
    Ok(normalized)
}

fn validate_input(input: MessengerInput) -> Result<(String, String, String), MessengerError> {
    let name = input.name.trim().to_string();
    if name.is_empty() || name.chars().count() > MAX_MESSENGER_NAME_LEN {
        return Err(MessengerError::InvalidName);
    }
    let url = normalize_messenger_url(&input.url)?;
    let note = input.note.trim().to_string();
    if note.chars().count() > MAX_MESSENGER_NOTE_LEN {
        return Err(MessengerError::InvalidNote);
    }
    Ok((name, url, note))
}

fn url_dedup_key(url: &str) -> &str {
    url.trim_end_matches('/')
}

pub fn default_messengers_file(browser_cast_file: &Path) -> PathBuf {
    browser_cast_file
        .parent()
        .unwrap_or_else(|| Path::new("/var/lib/engram/data"))
        .join("messengers.json")
}

pub struct MessengersStore {
    path: PathBuf,
    entries: RwLock<Vec<MessengerEntry>>,
}

impl MessengersStore {
    pub fn load_or_default(path: PathBuf) -> Self {
        let entries = match fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str::<MessengersFile>(&raw) {
                Ok(parsed) => parsed.entries,
                Err(err) => {
                    warn!(
                        path = %path.display(),
                        error = %err,
                        "Failed to parse messengers.json; starting with an empty list"
                    );
                    Vec::new()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => {
                warn!(
                    path = %path.display(),
                    error = %err,
                    "Failed to read messengers.json; starting with an empty list"
                );
                Vec::new()
            }
        };
        Self {
            path,
            entries: RwLock::new(entries),
        }
    }

    pub fn list(&self) -> Vec<MessengerEntry> {
        self.entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn create(&self, input: MessengerInput) -> Result<MessengerEntry, MessengerError> {
        let (name, url, note) = validate_input(input)?;
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let key = url_dedup_key(&url);
        if guard.iter().any(|e| url_dedup_key(&e.url) == key) {
            return Err(MessengerError::DuplicateUrl);
        }

        let entry = MessengerEntry {
            id: Uuid::new_v4().simple().to_string()[..12].to_string(),
            name,
            url,
            note,
            updated_at: Utc::now().to_rfc3339(),
        };
        let mut next = guard.clone();
        next.push(entry.clone());
        self.persist(&next)?;
        *guard = next;
        Ok(entry)
    }

    pub fn update(
        &self,
        id: &str,
        input: MessengerInput,
    ) -> Result<MessengerEntry, MessengerError> {
        if !valid_messenger_id(id) {
            return Err(MessengerError::InvalidId);
        }
        let (name, url, note) = validate_input(input)?;
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let Some(pos) = guard.iter().position(|e| e.id == id) else {
            return Err(MessengerError::NotFound);
        };
        let key = url_dedup_key(&url);
        if guard
            .iter()
            .enumerate()
            .any(|(i, e)| i != pos && url_dedup_key(&e.url) == key)
        {
            return Err(MessengerError::DuplicateUrl);
        }

        let updated = MessengerEntry {
            id: id.to_string(),
            name,
            url,
            note,
            updated_at: Utc::now().to_rfc3339(),
        };
        let mut next = guard.clone();
        next[pos] = updated.clone();
        self.persist(&next)?;
        *guard = next;
        Ok(updated)
    }

    pub fn delete(&self, id: &str) -> Result<(), MessengerError> {
        if !valid_messenger_id(id) {
            return Err(MessengerError::InvalidId);
        }
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let Some(pos) = guard.iter().position(|e| e.id == id) else {
            return Err(MessengerError::NotFound);
        };
        let mut next = guard.clone();
        next.remove(pos);
        self.persist(&next)?;
        *guard = next;
        Ok(())
    }

    fn persist(&self, entries: &[MessengerEntry]) -> Result<(), MessengerError> {
        let data = MessengersFile {
            version: MESSENGERS_FILE_VERSION,
            entries: entries.to_vec(),
        };
        let bytes = serde_json::to_vec_pretty(&data)
            .map_err(|e| MessengerError::WriteFailed(e.to_string()))?;
        atomic_write_file(&self.path, &bytes)
            .map_err(|e| MessengerError::WriteFailed(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_url_validates_and_normalizes() {
        assert_eq!(
            normalize_messenger_url("web.telegram.org").unwrap(),
            "https://web.telegram.org"
        );
        assert_eq!(
            normalize_messenger_url("  https://WEB.WhatsApp.com/  ").unwrap(),
            "https://web.whatsapp.com"
        );
        assert_eq!(
            normalize_messenger_url("https://app.slack.com/client/T1/C2").unwrap(),
            "https://app.slack.com/client/T1/C2"
        );

        assert_eq!(
            normalize_messenger_url(""),
            Err(MessengerError::InvalidUrl)
        );
        assert_eq!(
            normalize_messenger_url("javascript:alert(1)"),
            Err(MessengerError::InvalidUrl)
        );
        assert_eq!(
            normalize_messenger_url("ftp://example.com"),
            Err(MessengerError::InvalidUrl)
        );
        assert_eq!(
            normalize_messenger_url("https://user:pass@example.com"),
            Err(MessengerError::InvalidUrl)
        );
        assert_eq!(
            normalize_messenger_url("https://example.com/with space"),
            Err(MessengerError::InvalidUrl)
        );
    }

    #[test]
    fn store_crud_dedupe_and_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("messengers.json");

        let store = MessengersStore::load_or_default(path.clone());
        assert!(store.list().is_empty());

        let tg = store
            .create(MessengerInput {
                name: "  Telegram  ".to_string(),
                url: "web.telegram.org/".to_string(),
                note: "  личный  ".to_string(),
            })
            .unwrap();
        assert_eq!(tg.name, "Telegram");
        assert_eq!(tg.url, "https://web.telegram.org");
        assert_eq!(tg.note, "личный");

        // Duplicate normalized URL is rejected.
        assert_eq!(
            store.create(MessengerInput {
                name: "TG dup".to_string(),
                url: "https://WEB.TELEGRAM.ORG".to_string(),
                note: String::new(),
            }),
            Err(MessengerError::DuplicateUrl)
        );

        let wa = store
            .create(MessengerInput {
                name: "WhatsApp".to_string(),
                url: "https://web.whatsapp.com".to_string(),
                note: String::new(),
            })
            .unwrap();

        // Reload from disk.
        let reloaded = MessengersStore::load_or_default(path.clone());
        assert_eq!(reloaded.list().len(), 2);

        // Update rejects colliding with another entry's URL.
        assert_eq!(
            reloaded.update(
                &wa.id,
                MessengerInput {
                    name: "WhatsApp".to_string(),
                    url: "https://web.telegram.org".to_string(),
                    note: String::new(),
                },
            ),
            Err(MessengerError::DuplicateUrl)
        );

        let updated = reloaded
            .update(
                &wa.id,
                MessengerInput {
                    name: "WhatsApp Work".to_string(),
                    url: "https://web.whatsapp.com/".to_string(),
                    note: "рабочий".to_string(),
                },
            )
            .unwrap();
        assert_eq!(updated.name, "WhatsApp Work");
        assert_eq!(updated.note, "рабочий");

        reloaded.delete(&tg.id).unwrap();
        assert_eq!(reloaded.delete(&tg.id), Err(MessengerError::NotFound));
        assert_eq!(reloaded.list().len(), 1);
    }

    #[test]
    fn corrupt_file_loads_empty_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("messengers.json");
        fs::write(&path, "{not valid json").unwrap();

        let store = MessengersStore::load_or_default(path);
        assert!(store.list().is_empty());
    }
}
