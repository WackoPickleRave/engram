use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{Duration as ChronoDuration, Utc};
use reqwest::Client;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::debug;
use uuid::Uuid;

use crate::dialogue::fsm::ResponseAudioTarget;
use crate::state::{
    iso_utc, truncate_utf8_bytes, StateStore, T3WatchRecord, TaskEventRef, TranscriptKind,
};

const WATCH_TTL: Duration = Duration::from_secs(30 * 60);

pub type T3NotifyFn = Arc<dyn Fn(&str, &str, &str, &str) + Send + Sync>;
pub type T3TargetedNotifyFn =
    Arc<dyn Fn(&str, &str, &str, &str, ResponseAudioTarget) + Send + Sync>;

#[derive(Debug, Clone, Serialize)]
pub struct T3WatchSummary {
    pub watch_id: String,
    pub thread_id: String,
    pub subject: String,
    pub age_sec: u64,
}

#[derive(Debug, Clone)]
struct T3WatchEntry {
    watch_id: String,
    thread_id: String,
    run_id: Option<String>,
    subject: String,
    created_at: Instant,
    expires_at: Instant,
    created_utc: String,
    expires_utc: String,
    audio_target: ResponseAudioTarget,
}

pub struct T3WatchManager {
    bridge_url: String,
    bridge_token: String,
    poll_interval: Duration,
    http: Client,
    watches: Arc<Mutex<Vec<T3WatchEntry>>>,
    wake: Arc<Notify>,
    on_notify: T3NotifyFn,
    on_notify_targeted: Option<T3TargetedNotifyFn>,
    state_store: Option<StateStore>,
    worker: tokio::sync::Mutex<Option<JoinHandle<()>>>,
}

impl T3WatchManager {
    pub fn new(
        bridge_url: String,
        bridge_token: String,
        poll_interval_sec: u64,
        on_notify: T3NotifyFn,
    ) -> Self {
        let http = Client::builder()
            .connect_timeout(Duration::from_millis(2500))
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| Client::new());

        Self {
            bridge_url: bridge_url.trim().trim_end_matches('/').to_string(),
            bridge_token: bridge_token.trim().to_string(),
            poll_interval: Duration::from_secs(poll_interval_sec.clamp(2, 60)),
            http,
            watches: Arc::new(Mutex::new(Vec::new())),
            wake: Arc::new(Notify::new()),
            on_notify,
            on_notify_targeted: None,
            state_store: None,
            worker: tokio::sync::Mutex::new(None),
        }
    }

    pub fn with_targeted_notify(mut self, cb: T3TargetedNotifyFn) -> Self {
        self.on_notify_targeted = Some(cb);
        self
    }

    pub fn with_state_store(mut self, state_store: StateStore) -> Self {
        self.state_store = Some(state_store);
        self
    }

    fn sync_watch_to_state(
        &self,
        entry: &T3WatchEntry,
        status: &str,
        reply_preview: Option<String>,
    ) {
        let Some(ref store) = self.state_store else {
            return;
        };
        store.upsert_t3_watch(T3WatchRecord {
            watch_id: entry.watch_id.clone(),
            thread_id: entry.thread_id.clone(),
            subject: entry.subject.clone(),
            status: status.to_string(),
            created_at: entry.created_utc.clone(),
            updated_at: iso_utc(None),
            expires_at: entry.expires_utc.clone(),
            reply_preview,
        });
    }

    fn emit_watch_transcript(
        &self,
        entry: &T3WatchEntry,
        status: &str,
        text: String,
        summary: Option<String>,
    ) {
        let Some(ref store) = self.state_store else {
            return;
        };
        let title = if entry.subject.is_empty() {
            format!("T3 Code ({})", entry.thread_id)
        } else {
            format!("T3 Code: {}", entry.subject)
        };
        store.add_event_transcript(
            TranscriptKind::T3Watch,
            text,
            TaskEventRef {
                source: "t3_watch".to_string(),
                task_id: entry.watch_id.clone(),
                title,
                status: status.to_string(),
                summary,
            },
        );
    }

    pub async fn start(self: &Arc<Self>) {
        let mut guard = self.worker.lock().await;
        if guard.is_some() {
            return;
        }
        let this = Arc::clone(self);
        let handle = tokio::spawn(async move {
            this.run_loop().await;
        });
        *guard = Some(handle);
    }

    pub fn register(
        &self,
        thread_id: String,
        run_id: Option<String>,
        subject: String,
    ) -> String {
        self.register_with_target(thread_id, run_id, subject, ResponseAudioTarget::Station)
    }

    pub fn register_with_target(
        &self,
        thread_id: String,
        run_id: Option<String>,
        subject: String,
        audio_target: ResponseAudioTarget,
    ) -> String {
        let watch_id = format!("t3w-{}", &Uuid::new_v4().simple().to_string()[..8]);
        let now = Instant::now();
        let now_utc = Utc::now();
        let created_utc = iso_utc(Some(now_utc));
        let expires_utc = iso_utc(Some(
            now_utc + ChronoDuration::seconds(WATCH_TTL.as_secs() as i64),
        ));
        let entry = T3WatchEntry {
            watch_id: watch_id.clone(),
            thread_id: thread_id.trim().to_string(),
            run_id: run_id
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            subject: subject.trim().to_string(),
            created_at: now,
            expires_at: now + WATCH_TTL,
            created_utc,
            expires_utc,
            audio_target,
        };
        {
            let mut guard = self.watches.lock().unwrap();
            guard.retain(|w| w.thread_id != entry.thread_id);
            guard.push(entry.clone());
        }
        self.sync_watch_to_state(&entry, "waiting", None);
        self.wake.notify_one();
        watch_id
    }

    pub fn list(&self) -> Vec<T3WatchSummary> {
        let now = Instant::now();
        let guard = self.watches.lock().unwrap();
        guard
            .iter()
            .map(|w| T3WatchSummary {
                watch_id: w.watch_id.clone(),
                thread_id: w.thread_id.clone(),
                subject: w.subject.clone(),
                age_sec: now.saturating_duration_since(w.created_at).as_secs(),
            })
            .collect()
    }

    async fn run_loop(&self) {
        loop {
            let has_watches = { !self.watches.lock().unwrap().is_empty() };
            if !has_watches {
                self.wake.notified().await;
                continue;
            }
            self.poll_once().await;
            tokio::select! {
                _ = tokio::time::sleep(self.poll_interval) => {}
                _ = self.wake.notified() => {}
            }
        }
    }

    async fn poll_once(&self) {
        let now = Instant::now();
        let (snapshot, expired): (Vec<T3WatchEntry>, Vec<T3WatchEntry>) = {
            let mut guard = self.watches.lock().unwrap();
            let mut active = Vec::new();
            let mut exp = Vec::new();
            for entry in guard.drain(..) {
                if now >= entry.expires_at {
                    exp.push(entry);
                } else {
                    active.push(entry);
                }
            }
            *guard = active.clone();
            (active, exp)
        };

        for entry in expired {
            self.sync_watch_to_state(&entry, "expired", None);
        }

        for entry in snapshot {
            match self.check_thread(&entry).await {
                Ok(Some((status, reply_text))) => {
                    {
                        let mut guard = self.watches.lock().unwrap();
                        guard.retain(|w| w.watch_id != entry.watch_id);
                    }
                    let preview = truncate_utf8_bytes(&reply_text, 240);
                    let watch_status = if status == "failed" || status == "error" {
                        "failed"
                    } else {
                        "replied"
                    };
                    self.sync_watch_to_state(&entry, watch_status, Some(preview.clone()));
                    let title = if entry.subject.is_empty() {
                        "T3 Code".to_string()
                    } else {
                        format!("T3 Code: {}", entry.subject)
                    };
                    self.emit_watch_transcript(
                        &entry,
                        watch_status,
                        format!("{title} — {preview}"),
                        Some(preview.clone()),
                    );
                    if let Some(ref targeted) = self.on_notify_targeted {
                        targeted(
                            &entry.watch_id,
                            &title,
                            watch_status,
                            &preview,
                            entry.audio_target,
                        );
                    } else {
                        (self.on_notify)(&entry.watch_id, &title, watch_status, &preview);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    debug!("T3 bridge poll error for {}: {err}", entry.thread_id);
                }
            }
        }
    }

    async fn check_thread(&self, entry: &T3WatchEntry) -> Result<Option<(String, String)>, String> {
        let url = format!(
            "{}/api/t3/threads/{}?messages=5",
            self.bridge_url, entry.thread_id
        );
        let mut req = self.http.get(&url);
        if !self.bridge_token.is_empty() {
            req = req.bearer_auth(&self.bridge_token);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("bridge unreachable: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("bridge returned {}", resp.status()));
        }
        let val: Value = resp
            .json()
            .await
            .map_err(|e| format!("invalid json: {e}"))?;
        let data = val.get("data").unwrap_or(&val);
        let status = data
            .get("status")
            .or_else(|| data.pointer("/thread/status"))
            .and_then(|v| v.as_str())
            .unwrap_or("running");

        let is_done = matches!(
            status,
            "completed" | "idle" | "failed" | "error" | "interrupted" | "cancelled"
        );
        if !is_done {
            return Ok(None);
        }

        if let Some(ref expected_run) = entry.run_id {
            if let Some(latest_run) = data
                .get("latestRunId")
                .or_else(|| data.pointer("/thread/latestRunId"))
                .and_then(|v| v.as_str())
            {
                if latest_run != expected_run && status == "running" {
                    return Ok(None);
                }
            }
        }

        let reply_text = extract_latest_assistant_text(data)
            .unwrap_or_else(|| format!("Задача в T3 Code завершилась со статусом: {status}"));
        Ok(Some((status.to_string(), reply_text)))
    }
}

fn extract_latest_assistant_text(data: &Value) -> Option<String> {
    let messages = data
        .get("messages")
        .or_else(|| data.pointer("/thread/messages"))
        .and_then(|v| v.as_array())?;
    for msg in messages.iter().rev() {
        let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("");
        if role == "assistant" {
            if let Some(text) = msg
                .get("text")
                .or_else(|| msg.get("content"))
                .and_then(|v| v.as_str())
            {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}
