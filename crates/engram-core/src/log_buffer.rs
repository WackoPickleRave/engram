use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

use crate::state::truncate_utf8_bytes;

pub const DEFAULT_LOG_BUFFER_CAPACITY: usize = 1500;
pub const MAX_LOG_MESSAGE_BYTES: usize = 8192;
const LOG_BROADCAST_CAPACITY: usize = 512;
pub const LOG_SOURCE_CORE: &str = "core";
pub const LOG_SOURCE_OPENCODE: &str = "opencode";
pub const AVAILABLE_LOG_SOURCES: &[&str] = &[LOG_SOURCE_CORE, LOG_SOURCE_OPENCODE];

pub fn source_for_target(target: &str) -> &'static str {
    if target == LOG_SOURCE_OPENCODE
        || target.starts_with("opencode::")
        || target.starts_with("engram_core::opencode")
    {
        LOG_SOURCE_OPENCODE
    } else {
        LOG_SOURCE_CORE
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    pub seq: u64,
    pub timestamp: String,
    pub level: String,
    pub target: String,
    pub source: String,
    pub message: String,
}

#[derive(Debug, Clone, Default)]
pub struct LogQueryFilter {
    pub min_level: Option<LogSeverity>,
    pub query: Option<String>,
    pub after_seq: Option<u64>,
    pub limit: Option<usize>,
    pub source: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogSeverity {
    Trace = 0,
    Debug = 1,
    Info = 2,
    Warn = 3,
    Error = 4,
}

impl LogSeverity {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "trace" => Some(Self::Trace),
            "debug" => Some(Self::Debug),
            "info" => Some(Self::Info),
            "warn" | "warning" => Some(Self::Warn),
            "error" | "err" => Some(Self::Error),
            _ => None,
        }
    }

    pub fn from_tracing_level(level: &Level) -> Self {
        match *level {
            Level::ERROR => Self::Error,
            Level::WARN => Self::Warn,
            Level::INFO => Self::Info,
            Level::DEBUG => Self::Debug,
            Level::TRACE => Self::Trace,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogSnapshot {
    pub entries: Vec<LogEntry>,
    pub capacity: usize,
    pub total_buffered: usize,
    pub latest_seq: u64,
}

struct LogBufferInner {
    capacity: usize,
    entries: RwLock<VecDeque<LogEntry>>,
    next_seq: AtomicU64,
    tx: broadcast::Sender<LogEntry>,
}

#[derive(Clone)]
pub struct LogBuffer {
    inner: Arc<LogBufferInner>,
}

impl Default for LogBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_LOG_BUFFER_CAPACITY)
    }
}

impl LogBuffer {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        let (tx, _) = broadcast::channel(LOG_BROADCAST_CAPACITY);
        Self {
            inner: Arc::new(LogBufferInner {
                capacity: cap,
                entries: RwLock::new(VecDeque::with_capacity(cap.min(1024))),
                next_seq: AtomicU64::new(1),
                tx,
            }),
        }
    }

    pub fn capacity(&self) -> usize {
        self.inner.capacity
    }

    pub fn push(&self, level: &str, target: &str, source: &str, message: String) -> LogEntry {
        let seq = self.inner.next_seq.fetch_add(1, Ordering::Relaxed);
        let truncated = truncate_utf8_bytes(&message, MAX_LOG_MESSAGE_BYTES);
        let entry = LogEntry {
            seq,
            timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            level: level.to_ascii_uppercase(),
            target: target.to_string(),
            source: source.to_string(),
            message: truncated,
        };

        {
            let mut guard = self
                .inner
                .entries
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.len() >= self.inner.capacity {
                guard.pop_front();
            }
            guard.push_back(entry.clone());
        }

        let _ = self.inner.tx.send(entry.clone());
        entry
    }

    pub fn subscribe(&self) -> broadcast::Receiver<LogEntry> {
        self.inner.tx.subscribe()
    }

    pub fn snapshot(&self, filter: &LogQueryFilter) -> LogSnapshot {
        let guard = self
            .inner
            .entries
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let total_buffered = guard.len();
        let latest_seq = guard.back().map(|e| e.seq).unwrap_or(0);
        let entries = filter_log_entries(guard.iter(), filter, self.inner.capacity);
        LogSnapshot {
            entries,
            capacity: self.inner.capacity,
            total_buffered,
            latest_seq,
        }
    }

    pub fn layer(&self) -> LogBufferLayer {
        LogBufferLayer {
            buffer: self.clone(),
        }
    }
}

pub fn filter_log_entries<'a, I>(
    iter: I,
    filter: &LogQueryFilter,
    max_limit: usize,
) -> Vec<LogEntry>
where
    I: IntoIterator<Item = &'a LogEntry>,
{
    let needle = filter
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());
    let source_filter = filter
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"));
    let limit = filter
        .limit
        .unwrap_or(500)
        .clamp(1, max_limit.max(1));

    let mut matched: Vec<LogEntry> = iter
        .into_iter()
        .filter(|entry| {
            if let Some(after) = filter.after_seq {
                if entry.seq <= after {
                    return false;
                }
            }
            if let Some(src) = source_filter {
                if !entry.source.eq_ignore_ascii_case(src) {
                    return false;
                }
            }
            if let Some(min_lvl) = filter.min_level {
                let entry_lvl = LogSeverity::parse(&entry.level).unwrap_or(LogSeverity::Info);
                if entry_lvl < min_lvl {
                    return false;
                }
            }
            if let Some(ref q) = needle {
                let in_msg = entry.message.to_ascii_lowercase().contains(q);
                let in_target = entry.target.to_ascii_lowercase().contains(q);
                if !in_msg && !in_target {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();

    if matched.len() > limit {
        let drop_count = matched.len() - limit;
        matched.drain(0..drop_count);
    }
    matched
}

pub fn demo_log_entries() -> Vec<LogEntry> {
    let now = Utc::now();
    let samples = [
        (
            -42,
            "INFO",
            "engram_core",
            "Rendered OpenCode config to /var/lib/engram/opencode/opencode.json",
        ),
        (
            -40,
            "INFO",
            "engram_core::memory",
            "Obsidian vault ready at /var/lib/engram/vault",
        ),
        (
            -38,
            "INFO",
            "engram_core::http_server",
            "Admin HTTP server listening on 0.0.0.0:8099, TTS HTTP server on 0.0.0.0:8095",
        ),
        (
            -35,
            "INFO",
            "engram_core::pulsar_bridge",
            "Connected to Station 2 via ESPHome Native API (Noise PSK)",
        ),
        (
            -31,
            "WARN",
            "engram_core::media_client",
            "Music Assistant probe returned degraded: login required",
        ),
        (
            -24,
            "INFO",
            "engram_core::dialogue::fsm",
            "Wake word detected, starting voice turn (pipeline=realtime)",
        ),
        (
            -22,
            "DEBUG",
            "engram_core::opencode::realtime_ws",
            "Qwen Realtime WebSocket session ready (voice=Tina, 24kHz PCM)",
        ),
        (
            -18,
            "INFO",
            "engram_core::opencode::client",
            "OpenCode turn completed (model=qwen/qwen3.8-omni-flash)",
        ),
        (
            -9,
            "ERROR",
            "engram_core::t3_watch",
            "T3 bridge unreachable: connection refused (retrying in 5s)",
        ),
        (
            -2,
            "INFO",
            "engram_core",
            "ENGRAM Core demo log stream active",
        ),
    ];

    samples
        .iter()
        .enumerate()
        .map(|(idx, (offset_sec, level, target, msg))| LogEntry {
            seq: (idx + 1) as u64,
            timestamp: (now + chrono::Duration::seconds(*offset_sec))
                .to_rfc3339_opts(SecondsFormat::Millis, true),
            level: (*level).to_string(),
            target: (*target).to_string(),
            source: source_for_target(target).to_string(),
            message: (*msg).to_string(),
        })
        .collect()
}

#[derive(Clone)]
pub struct LogBufferLayer {
    buffer: LogBuffer,
}

#[derive(Default)]
struct MessageVisitor {
    message: Option<String>,
    fields: Vec<(String, String)>,
}

impl MessageVisitor {
    fn into_message(self) -> String {
        let mut out = self.message.unwrap_or_default();
        for (k, v) in self.fields {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&k);
            out.push('=');
            out.push_str(&v);
        }
        out
    }
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let rendered = format!("{value:?}");
        if field.name() == "message" {
            self.message = Some(rendered);
        } else {
            self.fields.push((field.name().to_string(), rendered));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        } else {
            self.fields
                .push((field.name().to_string(), value.to_string()));
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }
}

impl<S: Subscriber> Layer<S> for LogBufferLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        let message = visitor.into_message();
        let source = source_for_target(meta.target());
        self.buffer
            .push(meta.level().as_str(), meta.target(), source, message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn ring_buffer_evicts_oldest_and_keeps_monotonic_seq() {
        let buf = LogBuffer::new(3);
        let e1 = buf.push("INFO", "mod::a", "core", "first".into());
        let e2 = buf.push("WARN", "mod::b", "core", "second".into());
        let e3 = buf.push("ERROR", "mod::c", "core", "third".into());
        let e4 = buf.push("DEBUG", "mod::d", "core", "fourth".into());

        assert_eq!((e1.seq, e2.seq, e3.seq, e4.seq), (1, 2, 3, 4));
        let snap = buf.snapshot(&LogQueryFilter::default());
        assert_eq!(snap.capacity, 3);
        assert_eq!(snap.total_buffered, 3);
        assert_eq!(snap.latest_seq, 4);
        assert_eq!(
            snap.entries.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
    }

    #[test]
    fn snapshot_filters_by_level_query_after_seq_and_limit() {
        let buf = LogBuffer::new(10);
        buf.push("DEBUG", "engram_core::ml", "core", "vad frame".into());
        buf.push("INFO", "engram_core::fsm", "core", "turn started".into());
        buf.push("WARN", "engram_core::media", "core", "ducking timeout".into());
        buf.push("ERROR", "engram_core::fsm", "core", "tts failed".into());

        let warn_up = buf.snapshot(&LogQueryFilter {
            min_level: Some(LogSeverity::Warn),
            ..Default::default()
        });
        assert_eq!(
            warn_up.entries.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![3, 4]
        );

        let fsm_only = buf.snapshot(&LogQueryFilter {
            query: Some("FSM".into()),
            ..Default::default()
        });
        assert_eq!(
            fsm_only.entries.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![2, 4]
        );

        let incremental = buf.snapshot(&LogQueryFilter {
            after_seq: Some(2),
            limit: Some(1),
            ..Default::default()
        });
        assert_eq!(
            incremental.entries.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![4]
        );
    }

    #[test]
    fn tracing_layer_captures_message_and_structured_fields() {
        let buf = LogBuffer::new(16);
        let subscriber = tracing_subscriber::registry().with(buf.layer());
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(port = 8099, ok = false, "bind retry");
        });

        let snap = buf.snapshot(&LogQueryFilter::default());
        assert_eq!(snap.entries.len(), 1);
        let entry = &snap.entries[0];
        assert_eq!(entry.level, "WARN");
        assert_eq!(entry.source, "core");
        assert!(entry.message.contains("bind retry"));
        assert!(entry.message.contains("port=8099"));
        assert!(entry.message.contains("ok=false"));
    }

    #[test]
    fn tracing_layer_routes_opencode_target_to_opencode_source() {
        assert_eq!(source_for_target("engram_core::opencode::client"), "opencode");
        assert_eq!(source_for_target("engram_core::opencode::server"), "opencode");
        assert_eq!(source_for_target("engram_core::dialogue::fsm"), "core");

        let buf = LogBuffer::new(16);
        let subscriber = tracing_subscriber::registry().with(buf.layer());
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "engram_core::opencode::server", "opencode ready");
            tracing::info!(target: "engram_core::dialogue::fsm", "fsm ready");
        });

        let oc_only = buf.snapshot(&LogQueryFilter {
            source: Some("opencode".into()),
            ..Default::default()
        });
        assert_eq!(oc_only.entries.len(), 1);
        assert_eq!(oc_only.entries[0].source, "opencode");
        assert!(oc_only.entries[0].message.contains("opencode ready"));
    }
}
