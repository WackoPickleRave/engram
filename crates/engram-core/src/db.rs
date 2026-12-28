use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context, Result};
use rusqlite::{params, params_from_iter, Connection, OpenFlags, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::memory::{
    load_voice_thread_record, redact_secrets, truncate_head_tail_utf8, truncate_utf8_cap,
    TOOL_ARGS_MAX_BYTES, TOOL_RESULT_HEAD_BYTES, TOOL_RESULT_TAIL_BYTES,
};

const SCHEMA_VERSION: i32 = 2;
const READ_POOL_SIZE: usize = 2;
const ERROR_PREVIEW_MAX_BYTES: usize = 2048;

const SCHEMA_V1_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS threads (
    id TEXT PRIMARY KEY,
    opencode_session_id TEXT,
    title TEXT,
    status TEXT NOT NULL,
    close_reason TEXT,
    episode_id TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    last_user_turn_at_ms INTEGER,
    closed_at_ms INTEGER,
    dialogue_turns INTEGER NOT NULL DEFAULT 0,
    turns_since_compact INTEGER NOT NULL DEFAULT 0,
    compaction_count INTEGER NOT NULL DEFAULT 0,
    last_compacted_at_ms INTEGER,
    transcript_chars INTEGER NOT NULL DEFAULT 0,
    last_input_tokens INTEGER NOT NULL DEFAULT 0,
    rolling_summary TEXT,
    handoff_json TEXT
);

CREATE INDEX IF NOT EXISTS idx_threads_status_updated
    ON threads(status, COALESCE(last_user_turn_at_ms, created_at_ms) DESC);

CREATE TABLE IF NOT EXISTS messages (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT UNIQUE NOT NULL,
    thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    turn_id TEXT,
    role TEXT NOT NULL,
    kind TEXT,
    channel TEXT,
    content TEXT NOT NULL,
    reasoning_summary TEXT,
    choices_json TEXT,
    task_ref_json TEXT,
    interrupted INTEGER NOT NULL DEFAULT 0,
    latency_json TEXT,
    created_at_ms INTEGER NOT NULL,
    consolidate_eligible INTEGER NOT NULL DEFAULT 0,
    consolidated_at_ms INTEGER,
    consolidation_attempts INTEGER NOT NULL DEFAULT 0,
    consolidation_error TEXT
);

CREATE INDEX IF NOT EXISTS idx_messages_thread_seq
    ON messages(thread_id, seq DESC);

CREATE INDEX IF NOT EXISTS idx_messages_unconsolidated
    ON messages(thread_id, seq ASC)
    WHERE consolidate_eligible = 1 AND consolidated_at_ms IS NULL;

CREATE TABLE IF NOT EXISTS tool_calls (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    turn_id TEXT,
    message_seq INTEGER REFERENCES messages(seq) ON DELETE SET NULL,
    call_id TEXT,
    kind TEXT,
    name TEXT NOT NULL,
    args_json TEXT,
    result_preview TEXT,
    status TEXT NOT NULL,
    started_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER,
    duration_ms INTEGER
);

CREATE INDEX IF NOT EXISTS idx_tool_calls_thread_turn
    ON tool_calls(thread_id, turn_id, id ASC);

CREATE INDEX IF NOT EXISTS idx_tool_calls_msg
    ON tool_calls(message_seq);

CREATE TABLE IF NOT EXISTS background_tasks (
    task_id TEXT PRIMARY KEY,
    title TEXT,
    status TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT 'background',
    summary TEXT,
    progress TEXT,
    error TEXT,
    steps_json TEXT,
    output_tail TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    content,
    reasoning_summary,
    content='messages',
    content_rowid='seq',
    tokenize='unicode61'
);

CREATE TRIGGER IF NOT EXISTS messages_fts_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, content, reasoning_summary)
    VALUES (new.seq, new.content, COALESCE(new.reasoning_summary, ''));
END;

CREATE TRIGGER IF NOT EXISTS messages_fts_ad AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, content, reasoning_summary)
    VALUES ('delete', old.seq, old.content, COALESCE(old.reasoning_summary, ''));
END;

CREATE TRIGGER IF NOT EXISTS messages_fts_au AFTER UPDATE OF content, reasoning_summary ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, content, reasoning_summary)
    VALUES ('delete', old.seq, old.content, COALESCE(old.reasoning_summary, ''));
    INSERT INTO messages_fts(rowid, content, reasoning_summary)
    VALUES (new.seq, new.content, COALESCE(new.reasoning_summary, ''));
END;
"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadRow {
    pub id: String,
    pub opencode_session_id: Option<String>,
    pub title: Option<String>,
    pub status: String,
    pub close_reason: Option<String>,
    pub episode_id: String,
    pub created_at_ms: i64,
    pub last_user_turn_at_ms: Option<i64>,
    pub closed_at_ms: Option<i64>,
    pub dialogue_turns: u32,
    pub turns_since_compact: u32,
    pub compaction_count: u32,
    pub last_compacted_at_ms: Option<i64>,
    pub transcript_chars: u64,
    pub last_input_tokens: u64,
    pub rolling_summary: Option<String>,
    pub handoff_json: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewThread {
    pub id: String,
    pub opencode_session_id: Option<String>,
    pub title: Option<String>,
    pub episode_id: String,
    pub created_at_ms: i64,
    pub handoff_json: Option<String>,
}

impl NewThread {
    pub fn new(created_at_ms: i64) -> Self {
        let id = format!("thr_{}", uuid::Uuid::new_v4().simple());
        let episode_id = format!("episode:thread:{id}");
        Self {
            id,
            opencode_session_id: None,
            title: None,
            episode_id,
            created_at_ms,
            handoff_json: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageRow {
    pub seq: i64,
    pub id: String,
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub role: String,
    pub kind: Option<String>,
    pub channel: Option<String>,
    pub content: String,
    pub reasoning_summary: Option<String>,
    pub choices_json: Option<String>,
    pub task_ref_json: Option<String>,
    pub interrupted: bool,
    pub latency_json: Option<String>,
    pub created_at_ms: i64,
    pub consolidate_eligible: bool,
    pub consolidated_at_ms: Option<i64>,
    pub consolidation_attempts: u32,
    pub consolidation_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewMessage {
    pub id: String,
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub role: String,
    pub kind: Option<String>,
    pub channel: Option<String>,
    pub content: String,
    pub reasoning_summary: Option<String>,
    pub choices_json: Option<String>,
    pub task_ref_json: Option<String>,
    pub interrupted: bool,
    pub latency_json: Option<String>,
    pub created_at_ms: i64,
    pub consolidate_eligible: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ThreadCounterBump {
    pub dialogue_turns_delta: u32,
    pub turns_since_compact_delta: u32,
    pub transcript_chars_delta: u64,
    pub last_user_turn_at_ms: Option<i64>,
    pub fallback_title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallRow {
    pub id: i64,
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub message_seq: Option<i64>,
    pub call_id: Option<String>,
    pub kind: Option<String>,
    pub name: String,
    pub args_json: Option<String>,
    pub result_preview: Option<String>,
    pub status: String,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub duration_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct NewToolCallStart {
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub message_seq: Option<i64>,
    pub call_id: Option<String>,
    pub kind: Option<String>,
    pub name: String,
    pub args_json: Option<String>,
    pub status: String,
    pub started_at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct ToolCallFinish {
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub call_id: Option<String>,
    pub name: Option<String>,
    pub args_json: Option<String>,
    pub result_preview: Option<String>,
    pub status: String,
    pub finished_at_ms: i64,
    pub duration_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageWithToolCalls {
    #[serde(flatten)]
    pub message: MessageRow,
    pub tool_calls: Vec<ToolCallRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagePage {
    pub messages: Vec<MessageWithToolCalls>,
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnPair {
    pub user_content: String,
    pub assistant_content: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSearchHit {
    pub seq: i64,
    pub message_id: String,
    pub thread_id: String,
    pub thread_title: Option<String>,
    pub thread_status: String,
    pub role: String,
    pub channel: Option<String>,
    pub content: String,
    pub snippet: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundTaskRow {
    pub task_id: String,
    pub title: Option<String>,
    pub status: String,
    #[serde(default = "default_background_task_kind")]
    pub kind: String,
    pub summary: Option<String>,
    pub progress: Option<String>,
    pub error: Option<String>,
    pub steps_json: Option<String>,
    pub output_tail: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

fn default_background_task_kind() -> String {
    "background".to_string()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartupRecoveryReport {
    pub tool_calls_interrupted: usize,
    pub background_tasks_interrupted: usize,
}

/// Embedded SQLite WAL ledger for threads, verbatim dialogue messages, tool calls,
/// memory consolidation watermarks, and background task history.
#[derive(Clone)]
pub struct ConversationDb {
    path: PathBuf,
    writer: Arc<Mutex<Connection>>,
    // shortcut: fixed 2-connection round-robin read pool; upgrade if concurrent UI traffic ever contends on reader mutexes
    readers: Arc<Vec<Mutex<Connection>>>,
    reader_idx: Arc<AtomicUsize>,
}

impl std::fmt::Debug for ConversationDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConversationDb")
            .field("path", &self.path)
            .finish()
    }
}

fn redact_opt(value: Option<&str>) -> Option<String> {
    value.map(redact_secrets)
}

fn sanitize_tool_args(value: Option<&str>) -> Option<String> {
    value.map(|raw| truncate_utf8_cap(&redact_secrets(raw), TOOL_ARGS_MAX_BYTES))
}

fn sanitize_tool_result(value: Option<&str>) -> Option<String> {
    value.map(|raw| {
        truncate_head_tail_utf8(
            &redact_secrets(raw),
            TOOL_RESULT_HEAD_BYTES,
            TOOL_RESULT_TAIL_BYTES,
        )
    })
}

fn sanitize_error(raw: &str) -> String {
    truncate_utf8_cap(&redact_secrets(raw), ERROR_PREVIEW_MAX_BYTES)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Convert arbitrary user search text into a safe FTS5 `MATCH` query by quoting every
/// alphanumeric token so punctuation and FTS5 operators (`-`, `:`, `"`, `*`, `NOT`, etc.)
/// never cause a syntax error.
pub fn build_fts5_match_query(raw: &str) -> Option<String> {
    let cleaned = raw.replace('"', " ");
    let quoted: Vec<String> = cleaned
        .split_whitespace()
        .filter(|tok| tok.chars().any(char::is_alphanumeric))
        .map(|tok| format!("\"{tok}\""))
        .collect();
    if quoted.is_empty() {
        None
    } else {
        Some(quoted.join(" "))
    }
}

fn configure_writer_connection(conn: &Connection) -> Result<()> {
    let _: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .context("failed to enable SQLite WAL journal_mode")?;
    conn.busy_timeout(std::time::Duration::from_millis(5000))
        .context("failed to set SQLite writer busy_timeout")?;
    conn.pragma_update(None, "synchronous", "NORMAL")
        .context("failed to set SQLite synchronous=NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")
        .context("failed to enable SQLite foreign_keys")?;
    conn.pragma_update(None, "temp_store", "MEMORY")
        .context("failed to set SQLite temp_store=MEMORY")?;
    conn.pragma_update(None, "cache_size", -8000)
        .context("failed to set SQLite writer cache_size")?;
    Ok(())
}

fn configure_reader_connection(conn: &Connection) -> Result<()> {
    conn.busy_timeout(std::time::Duration::from_millis(5000))
        .context("failed to set SQLite reader busy_timeout")?;
    conn.pragma_update(None, "temp_store", "MEMORY")
        .context("failed to set SQLite reader temp_store=MEMORY")?;
    conn.pragma_update(None, "cache_size", -4000)
        .context("failed to set SQLite reader cache_size")?;
    conn.pragma_update(None, "query_only", "ON")
        .context("failed to enable SQLite reader query_only")?;
    Ok(())
}

fn migrate_schema(conn: &mut Connection) -> Result<()> {
    let current: i32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .context("failed to read PRAGMA user_version")?;
    if current > SCHEMA_VERSION {
        return Err(anyhow!(
            "unsupported engram.db schema user_version={current} (max supported={SCHEMA_VERSION})"
        ));
    }
    if current < 1 {
        let tx = conn.transaction().context("failed to start schema v1 migration")?;
        tx.execute_batch(SCHEMA_V1_SQL)
            .context("failed to apply schema v1 DDL")?;
        tx.pragma_update(None, "user_version", 1)
            .context("failed to update PRAGMA user_version to 1")?;
        tx.commit().context("failed to commit schema v1 migration")?;
    }
    if current < 2 {
        let tx = conn.transaction().context("failed to start schema v2 migration")?;
        let has_kind: bool = {
            let mut stmt = tx
                .prepare("PRAGMA table_info(background_tasks)")
                .context("failed to inspect background_tasks columns")?;
            let cols = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            cols.iter().any(|c| c == "kind")
        };
        if !has_kind {
            tx.execute(
                "ALTER TABLE background_tasks ADD COLUMN kind TEXT NOT NULL DEFAULT 'background'",
                [],
            )
            .context("failed to add kind column to background_tasks")?;
        }
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)
            .context("failed to update PRAGMA user_version to 2")?;
        tx.commit().context("failed to commit schema v2 migration")?;
    }
    Ok(())
}

fn row_to_thread(row: &Row<'_>) -> rusqlite::Result<ThreadRow> {
    Ok(ThreadRow {
        id: row.get(0)?,
        opencode_session_id: row.get(1)?,
        title: row.get(2)?,
        status: row.get(3)?,
        close_reason: row.get(4)?,
        episode_id: row.get(5)?,
        created_at_ms: row.get(6)?,
        last_user_turn_at_ms: row.get(7)?,
        closed_at_ms: row.get(8)?,
        dialogue_turns: row.get::<_, i64>(9)?.max(0) as u32,
        turns_since_compact: row.get::<_, i64>(10)?.max(0) as u32,
        compaction_count: row.get::<_, i64>(11)?.max(0) as u32,
        last_compacted_at_ms: row.get(12)?,
        transcript_chars: row.get::<_, i64>(13)?.max(0) as u64,
        last_input_tokens: row.get::<_, i64>(14)?.max(0) as u64,
        rolling_summary: row.get(15)?,
        handoff_json: row.get(16)?,
    })
}

const THREAD_SELECT_COLS: &str = "\
    id, opencode_session_id, title, status, close_reason, episode_id, \
    created_at_ms, last_user_turn_at_ms, closed_at_ms, dialogue_turns, \
    turns_since_compact, compaction_count, last_compacted_at_ms, \
    transcript_chars, last_input_tokens, rolling_summary, handoff_json";

fn row_to_message(row: &Row<'_>) -> rusqlite::Result<MessageRow> {
    Ok(MessageRow {
        seq: row.get(0)?,
        id: row.get(1)?,
        thread_id: row.get(2)?,
        turn_id: row.get(3)?,
        role: row.get(4)?,
        kind: row.get(5)?,
        channel: row.get(6)?,
        content: row.get(7)?,
        reasoning_summary: row.get(8)?,
        choices_json: row.get(9)?,
        task_ref_json: row.get(10)?,
        interrupted: row.get::<_, i64>(11)? != 0,
        latency_json: row.get(12)?,
        created_at_ms: row.get(13)?,
        consolidate_eligible: row.get::<_, i64>(14)? != 0,
        consolidated_at_ms: row.get(15)?,
        consolidation_attempts: row.get::<_, i64>(16)?.max(0) as u32,
        consolidation_error: row.get(17)?,
    })
}

const MESSAGE_SELECT_COLS: &str = "\
    seq, id, thread_id, turn_id, role, kind, channel, content, \
    reasoning_summary, choices_json, task_ref_json, interrupted, \
    latency_json, created_at_ms, consolidate_eligible, consolidated_at_ms, \
    consolidation_attempts, consolidation_error";

fn row_to_tool_call(row: &Row<'_>) -> rusqlite::Result<ToolCallRow> {
    Ok(ToolCallRow {
        id: row.get(0)?,
        thread_id: row.get(1)?,
        turn_id: row.get(2)?,
        message_seq: row.get(3)?,
        call_id: row.get(4)?,
        kind: row.get(5)?,
        name: row.get(6)?,
        args_json: row.get(7)?,
        result_preview: row.get(8)?,
        status: row.get(9)?,
        started_at_ms: row.get(10)?,
        finished_at_ms: row.get(11)?,
        duration_ms: row.get(12)?,
    })
}

const TOOL_CALL_SELECT_COLS: &str = "\
    id, thread_id, turn_id, message_seq, call_id, kind, name, \
    args_json, result_preview, status, started_at_ms, finished_at_ms, duration_ms";

fn row_to_background_task(row: &Row<'_>) -> rusqlite::Result<BackgroundTaskRow> {
    Ok(BackgroundTaskRow {
        task_id: row.get(0)?,
        title: row.get(1)?,
        status: row.get(2)?,
        kind: row.get(3)?,
        summary: row.get(4)?,
        progress: row.get(5)?,
        error: row.get(6)?,
        steps_json: row.get(7)?,
        output_tail: row.get(8)?,
        created_at_ms: row.get(9)?,
        updated_at_ms: row.get(10)?,
    })
}

fn attach_tool_calls(
    conn: &Connection,
    rows: Vec<MessageRow>,
) -> rusqlite::Result<Vec<MessageWithToolCalls>> {
    let mut calls_by_msg: HashMap<i64, Vec<ToolCallRow>> = HashMap::new();
    if !rows.is_empty() {
        let placeholders = (1..=rows.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let tc_sql = format!(
            "SELECT {TOOL_CALL_SELECT_COLS} FROM tool_calls \
             WHERE message_seq IN ({placeholders}) \
             ORDER BY id ASC"
        );
        let mut tc_stmt = conn.prepare(&tc_sql)?;
        let seqs: Vec<i64> = rows.iter().map(|m| m.seq).collect();
        let calls = tc_stmt
            .query_map(params_from_iter(seqs), row_to_tool_call)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for tc in calls {
            if let Some(mseq) = tc.message_seq {
                calls_by_msg.entry(mseq).or_default().push(tc);
            }
        }
    }

    Ok(rows
        .into_iter()
        .map(|message| {
            let tool_calls = calls_by_msg.remove(&message.seq).unwrap_or_default();
            MessageWithToolCalls {
                message,
                tool_calls,
            }
        })
        .collect())
}

impl ConversationDb {
    /// Open or initialize `engram.db` synchronously (WAL mode, schema v1, writer + read-only pool).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create DB parent directory {}", parent.display())
            })?;
        }

        let mut writer = Connection::open(&path)
            .with_context(|| format!("failed to open SQLite DB {}", path.display()))?;
        configure_writer_connection(&writer)?;
        migrate_schema(&mut writer)?;

        let mut readers = Vec::with_capacity(READ_POOL_SIZE);
        for _ in 0..READ_POOL_SIZE {
            let conn = Connection::open_with_flags(
                &path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .with_context(|| format!("failed to open SQLite reader for {}", path.display()))?;
            configure_reader_connection(&conn)?;
            readers.push(Mutex::new(conn));
        }

        Ok(Self {
            path,
            writer: Arc::new(Mutex::new(writer)),
            readers: Arc::new(readers),
            reader_idx: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub async fn open_async(path: PathBuf) -> Result<Self> {
        tokio::task::spawn_blocking(move || Self::open(path))
            .await
            .context("SQLite open task panicked")?
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    async fn with_writer<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let writer = Arc::clone(&self.writer);
        tokio::task::spawn_blocking(move || {
            let mut conn = writer
                .lock()
                .map_err(|_| anyhow!("SQLite writer mutex poisoned"))?;
            f(&mut conn)
        })
        .await
        .context("SQLite writer blocking task panicked")?
    }

    async fn with_reader<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let readers = Arc::clone(&self.readers);
        let idx = self.reader_idx.fetch_add(1, Ordering::Relaxed) % READ_POOL_SIZE;
        tokio::task::spawn_blocking(move || {
            let conn = readers[idx]
                .lock()
                .map_err(|_| anyhow!("SQLite reader mutex poisoned"))?;
            f(&conn)
        })
        .await
        .context("SQLite reader blocking task panicked")?
    }

    // -------------------------------------------------------------------------
    // Threads
    // -------------------------------------------------------------------------

    pub async fn get_active_thread(&self) -> Result<Option<ThreadRow>> {
        self.with_reader(|conn| {
            let sql = format!(
                "SELECT {THREAD_SELECT_COLS} FROM threads \
                 WHERE status = 'active' \
                 ORDER BY COALESCE(last_user_turn_at_ms, created_at_ms) DESC, created_at_ms DESC \
                 LIMIT 1"
            );
            conn.query_row(&sql, [], row_to_thread)
                .optional()
                .context("failed to query active thread")
        })
        .await
    }

    pub async fn get_thread(&self, thread_id: &str) -> Result<Option<ThreadRow>> {
        let tid = thread_id.to_string();
        self.with_reader(move |conn| {
            let sql = format!("SELECT {THREAD_SELECT_COLS} FROM threads WHERE id = ?1");
            conn.query_row(&sql, params![tid], row_to_thread)
                .optional()
                .context("failed to query thread by id")
        })
        .await
    }

    pub async fn create_thread(&self, new_thread: NewThread) -> Result<ThreadRow> {
        self.with_writer(move |conn| {
            let title = redact_opt(new_thread.title.as_deref());
            let handoff_json = redact_opt(new_thread.handoff_json.as_deref());
            conn.execute(
                "INSERT INTO threads (
                    id, opencode_session_id, title, status, episode_id,
                    created_at_ms, handoff_json
                 ) VALUES (?1, ?2, ?3, 'active', ?4, ?5, ?6)",
                params![
                    new_thread.id,
                    new_thread.opencode_session_id,
                    title,
                    new_thread.episode_id,
                    new_thread.created_at_ms,
                    handoff_json,
                ],
            )
            .context("failed to insert thread")?;
            let sql = format!("SELECT {THREAD_SELECT_COLS} FROM threads WHERE id = ?1");
            conn.query_row(&sql, params![new_thread.id], row_to_thread)
                .context("failed to fetch created thread")
        })
        .await
    }

    pub async fn update_thread_opencode_session(
        &self,
        thread_id: &str,
        opencode_session_id: Option<&str>,
    ) -> Result<()> {
        let tid = thread_id.to_string();
        let sid = opencode_session_id.map(ToString::to_string);
        self.with_writer(move |conn| {
            conn.execute(
                "UPDATE threads SET opencode_session_id = ?1 WHERE id = ?2",
                params![sid, tid],
            )
            .context("failed to update thread opencode_session_id")?;
            Ok(())
        })
        .await
    }

    pub async fn record_thread_compaction(
        &self,
        thread_id: &str,
        compacted_at_ms: i64,
    ) -> Result<()> {
        let tid = thread_id.to_string();
        self.with_writer(move |conn| {
            conn.execute(
                "UPDATE threads
                 SET compaction_count = compaction_count + 1,
                     turns_since_compact = 0,
                     last_input_tokens = 0,
                     last_compacted_at_ms = ?1
                 WHERE id = ?2",
                params![compacted_at_ms, tid],
            )
            .context("failed to record thread compaction")?;
            Ok(())
        })
        .await
    }

    pub async fn update_thread_input_tokens(
        &self,
        thread_id: &str,
        last_input_tokens: u64,
    ) -> Result<()> {
        let tid = thread_id.to_string();
        let tokens = last_input_tokens.min(i64::MAX as u64) as i64;
        self.with_writer(move |conn| {
            conn.execute(
                "UPDATE threads SET last_input_tokens = ?1 WHERE id = ?2",
                params![tokens, tid],
            )
            .context("failed to update thread last_input_tokens")?;
            Ok(())
        })
        .await
    }

    pub async fn update_thread_summary(
        &self,
        thread_id: &str,
        rolling_summary: &str,
        title: Option<&str>,
    ) -> Result<()> {
        let tid = thread_id.to_string();
        let summary = redact_secrets(rolling_summary);
        let title = redact_opt(title);
        self.with_writer(move |conn| {
            conn.execute(
                "UPDATE threads
                 SET rolling_summary = ?1,
                     title = COALESCE(?2, title)
                 WHERE id = ?3",
                params![summary, title, tid],
            )
            .context("failed to update thread rolling summary")?;
            Ok(())
        })
        .await
    }

    pub async fn close_thread(
        &self,
        thread_id: &str,
        close_reason: &str,
        handoff_json: Option<&str>,
        closed_at_ms: i64,
    ) -> Result<()> {
        let tid = thread_id.to_string();
        let reason = redact_secrets(close_reason);
        let handoff = redact_opt(handoff_json);
        self.with_writer(move |conn| {
            conn.execute(
                "UPDATE threads
                 SET status = 'closed',
                     close_reason = ?1,
                     handoff_json = COALESCE(?2, handoff_json),
                     closed_at_ms = ?3
                 WHERE id = ?4",
                params![reason, handoff, closed_at_ms, tid],
            )
            .context("failed to close thread")?;
            Ok(())
        })
        .await
    }

    pub async fn list_threads(&self, limit: usize, offset: usize) -> Result<Vec<ThreadRow>> {
        let limit = limit.clamp(1, 500) as i64;
        let offset = offset.min(i64::MAX as usize) as i64;
        self.with_reader(move |conn| {
            let sql = format!(
                "SELECT {THREAD_SELECT_COLS} FROM threads \
                 ORDER BY CASE WHEN status = 'active' THEN 0 ELSE 1 END ASC, \
                          COALESCE(last_user_turn_at_ms, created_at_ms) DESC, \
                          created_at_ms DESC \
                 LIMIT ?1 OFFSET ?2"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(params![limit, offset], row_to_thread)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    // -------------------------------------------------------------------------
    // Messages & tool calls
    // -------------------------------------------------------------------------

    pub async fn insert_message(
        &self,
        msg: NewMessage,
        bump: Option<ThreadCounterBump>,
    ) -> Result<i64> {
        self.with_writer(move |conn| {
            let tx = conn.transaction().context("failed to start message tx")?;
            let content = redact_secrets(&msg.content);
            let reasoning = redact_opt(msg.reasoning_summary.as_deref());
            let choices = redact_opt(msg.choices_json.as_deref());
            let task_ref = redact_opt(msg.task_ref_json.as_deref());

            tx.execute(
                "INSERT INTO messages (
                    id, thread_id, turn_id, role, kind, channel, content,
                    reasoning_summary, choices_json, task_ref_json, interrupted,
                    latency_json, created_at_ms, consolidate_eligible
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    msg.id,
                    msg.thread_id,
                    msg.turn_id,
                    msg.role,
                    msg.kind,
                    msg.channel,
                    content,
                    reasoning,
                    choices,
                    task_ref,
                    i64::from(msg.interrupted),
                    msg.latency_json,
                    msg.created_at_ms,
                    i64::from(msg.consolidate_eligible),
                ],
            )
            .context("failed to insert message")?;
            let seq = tx.last_insert_rowid();

            if let Some(b) = bump {
                let title = redact_opt(b.fallback_title.as_deref());
                tx.execute(
                    "UPDATE threads
                     SET dialogue_turns = dialogue_turns + ?1,
                         turns_since_compact = turns_since_compact + ?2,
                         transcript_chars = transcript_chars + ?3,
                         last_user_turn_at_ms = COALESCE(?4, last_user_turn_at_ms),
                         title = CASE
                             WHEN (title IS NULL OR TRIM(title) = '') AND ?5 IS NOT NULL THEN ?5
                             ELSE title
                         END
                     WHERE id = ?6",
                    params![
                        i64::from(b.dialogue_turns_delta),
                        i64::from(b.turns_since_compact_delta),
                        b.transcript_chars_delta.min(i64::MAX as u64) as i64,
                        b.last_user_turn_at_ms,
                        title,
                        msg.thread_id,
                    ],
                )
                .context("failed to update thread counters on message insert")?;
            }

            tx.commit().context("failed to commit message tx")?;
            Ok(seq)
        })
        .await
    }

    pub async fn upsert_tool_call_start(&self, call: NewToolCallStart) -> Result<i64> {
        self.with_writer(move |conn| {
            let name = redact_secrets(&call.name);
            let args_json = sanitize_tool_args(call.args_json.as_deref());

            if let Some(ref cid) = call.call_id {
                let existing: Option<i64> = conn
                    .query_row(
                        "SELECT id FROM tool_calls WHERE thread_id = ?1 AND call_id = ?2 ORDER BY id DESC LIMIT 1",
                        params![call.thread_id, cid],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(existing_id) = existing {
                    conn.execute(
                        "UPDATE tool_calls
                         SET turn_id = COALESCE(?1, turn_id),
                             message_seq = COALESCE(?2, message_seq),
                             kind = COALESCE(?3, kind),
                             name = ?4,
                             args_json = COALESCE(?5, args_json),
                             status = ?6
                         WHERE id = ?7",
                        params![
                            call.turn_id,
                            call.message_seq,
                            call.kind,
                            name,
                            args_json,
                            call.status,
                            existing_id,
                        ],
                    )
                    .context("failed to update existing tool call start")?;
                    return Ok(existing_id);
                }
            }

            conn.execute(
                "INSERT INTO tool_calls (
                    thread_id, turn_id, message_seq, call_id, kind, name,
                    args_json, status, started_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    call.thread_id,
                    call.turn_id,
                    call.message_seq,
                    call.call_id,
                    call.kind,
                    name,
                    args_json,
                    call.status,
                    call.started_at_ms,
                ],
            )
            .context("failed to insert tool call start")?;
            Ok(conn.last_insert_rowid())
        })
        .await
    }

    pub async fn finish_tool_call(&self, finish: ToolCallFinish) -> Result<bool> {
        self.with_writer(move |conn| {
            let args_json = sanitize_tool_args(finish.args_json.as_deref());
            let result_preview = sanitize_tool_result(finish.result_preview.as_deref());

            let target: Option<(i64, i64)> = if let Some(ref cid) = finish.call_id {
                conn.query_row(
                    "SELECT id, started_at_ms FROM tool_calls
                     WHERE thread_id = ?1 AND call_id = ?2
                     ORDER BY id DESC LIMIT 1",
                    params![finish.thread_id, cid],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
            } else if let Some(ref turn_id) = finish.turn_id {
                if let Some(ref name) = finish.name {
                    conn.query_row(
                        "SELECT id, started_at_ms FROM tool_calls
                         WHERE thread_id = ?1 AND turn_id = ?2 AND name = ?3 AND finished_at_ms IS NULL
                         ORDER BY id DESC LIMIT 1",
                        params![finish.thread_id, turn_id, name],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?
                } else {
                    conn.query_row(
                        "SELECT id, started_at_ms FROM tool_calls
                         WHERE thread_id = ?1 AND turn_id = ?2 AND finished_at_ms IS NULL
                         ORDER BY id DESC LIMIT 1",
                        params![finish.thread_id, turn_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?
                }
            } else {
                None
            };

            let Some((id, started_at_ms)) = target else {
                return Ok(false);
            };
            let computed_duration = finish
                .duration_ms
                .unwrap_or_else(|| finish.finished_at_ms.saturating_sub(started_at_ms).max(0));

            conn.execute(
                "UPDATE tool_calls
                 SET args_json = COALESCE(?1, args_json),
                     result_preview = ?2,
                     status = ?3,
                     finished_at_ms = ?4,
                     duration_ms = ?5
                 WHERE id = ?6",
                params![
                    args_json,
                    result_preview,
                    finish.status,
                    finish.finished_at_ms,
                    computed_duration,
                    id,
                ],
            )
            .context("failed to finish tool call")?;
            Ok(true)
        })
        .await
    }

    pub async fn attach_turn_tool_calls_to_message(
        &self,
        thread_id: &str,
        turn_id: &str,
        message_seq: i64,
    ) -> Result<usize> {
        let tid = thread_id.to_string();
        let turn = turn_id.to_string();
        self.with_writer(move |conn| {
            let updated = conn
                .execute(
                    "UPDATE tool_calls
                     SET message_seq = ?1
                     WHERE thread_id = ?2 AND turn_id = ?3 AND message_seq IS NULL",
                    params![message_seq, tid, turn],
                )
                .context("failed to attach tool calls to message")?;
            Ok(updated)
        })
        .await
    }

    pub async fn list_thread_messages(
        &self,
        thread_id: &str,
        before_seq: Option<i64>,
        limit: usize,
    ) -> Result<MessagePage> {
        let tid = thread_id.to_string();
        let cap = limit.clamp(1, 500);
        let fetch_limit = (cap + 1) as i64;
        self.with_reader(move |conn| {
            let mut rows = if let Some(before) = before_seq {
                let sql = format!(
                    "SELECT {MESSAGE_SELECT_COLS} FROM messages \
                     WHERE thread_id = ?1 AND seq < ?2 \
                     ORDER BY seq DESC LIMIT ?3"
                );
                let mut stmt = conn.prepare(&sql)?;
                let collected = stmt
                    .query_map(params![tid, before, fetch_limit], row_to_message)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                collected
            } else {
                let sql = format!(
                    "SELECT {MESSAGE_SELECT_COLS} FROM messages \
                     WHERE thread_id = ?1 \
                     ORDER BY seq DESC LIMIT ?2"
                );
                let mut stmt = conn.prepare(&sql)?;
                let collected = stmt
                    .query_map(params![tid, fetch_limit], row_to_message)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                collected
            };

            let has_more = rows.len() > cap;
            if has_more {
                rows.truncate(cap);
            }
            rows.reverse();

            let messages = attach_tool_calls(conn, rows)?;

            Ok(MessagePage { messages, has_more })
        })
        .await
    }

    pub async fn get_recent_messages_for_thread(
        &self,
        thread_id: &str,
        limit: usize,
    ) -> Result<Vec<MessageWithToolCalls>> {
        Ok(self.list_thread_messages(thread_id, None, limit).await?.messages)
    }

    /// Return up to `limit` most recent messages across all threads in chronological (`seq ASC`)
    /// order, including attached `tool_calls`, for continuous live-feed hydration on startup.
    pub async fn get_recent_messages(&self, limit: usize) -> Result<Vec<MessageWithToolCalls>> {
        let cap = limit.clamp(1, 500) as i64;
        self.with_reader(move |conn| {
            let sql = format!(
                "SELECT {MESSAGE_SELECT_COLS} FROM messages \
                 ORDER BY seq DESC LIMIT ?1"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt
                .query_map(params![cap], row_to_message)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.reverse();
            Ok(attach_tool_calls(conn, rows)?)
        })
        .await
    }

    /// Return up to `max_pairs` most recent completed `(user, assistant)` exchanges in chronological order
    /// for zero-LLM session rotation handoffs.
    pub async fn get_last_turn_pairs(
        &self,
        thread_id: &str,
        max_pairs: usize,
    ) -> Result<Vec<TurnPair>> {
        if max_pairs == 0 {
            return Ok(Vec::new());
        }
        let tid = thread_id.to_string();
        let scan_limit = (max_pairs.saturating_mul(6).clamp(12, 120)) as i64;
        self.with_reader(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT role, content, created_at_ms
                 FROM messages
                 WHERE thread_id = ?1 AND consolidate_eligible = 1 AND role IN ('user', 'assistant')
                 ORDER BY seq DESC
                 LIMIT ?2",
            )?;
            let mut recent: Vec<(String, String, i64)> = stmt
                .query_map(params![tid, scan_limit], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            recent.reverse();

            let mut pairs = Vec::new();
            let mut pending_user: Option<String> = None;
            for (role, content, created_at_ms) in recent {
                match role.as_str() {
                    "user" => {
                        pending_user = Some(content);
                    }
                    "assistant" => {
                        if let Some(user_content) = pending_user.take() {
                            pairs.push(TurnPair {
                                user_content,
                                assistant_content: content,
                                created_at_ms,
                            });
                        }
                    }
                    _ => {}
                }
            }
            if pairs.len() > max_pairs {
                let drain = pairs.len() - max_pairs;
                pairs.drain(0..drain);
            }
            Ok(pairs)
        })
        .await
    }

    pub async fn search_messages_fts(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MessageSearchHit>> {
        let Some(fts_query) = build_fts5_match_query(query) else {
            return Ok(Vec::new());
        };
        let cap = limit.clamp(1, 200) as i64;
        self.with_reader(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT m.seq, m.id, m.thread_id, t.title, t.status, m.role, m.channel,
                        m.content, snippet(messages_fts, -1, char(57344), char(57345), '…', 18), m.created_at_ms
                 FROM messages_fts
                 JOIN messages m ON m.seq = messages_fts.rowid
                 JOIN threads t ON t.id = m.thread_id
                 WHERE messages_fts MATCH ?1
                 ORDER BY bm25(messages_fts), m.seq DESC
                 LIMIT ?2",
            )?;
            let hits = stmt
                .query_map(params![fts_query, cap], |row| {
                    Ok(MessageSearchHit {
                        seq: row.get(0)?,
                        message_id: row.get(1)?,
                        thread_id: row.get(2)?,
                        thread_title: row.get(3)?,
                        thread_status: row.get(4)?,
                        role: row.get(5)?,
                        channel: row.get(6)?,
                        content: row.get(7)?,
                        snippet: row.get(8)?,
                        created_at_ms: row.get(9)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(hits)
        })
        .await
    }

    // -------------------------------------------------------------------------
    // Memory consolidation watermarks
    // -------------------------------------------------------------------------

    pub async fn fetch_threads_with_unconsolidated(
        &self,
        max_attempts: u32,
    ) -> Result<Vec<ThreadRow>> {
        let max_att = i64::from(max_attempts);
        self.with_reader(move |conn| {
            let sql = format!(
                "SELECT {THREAD_SELECT_COLS} FROM threads t \
                 WHERE EXISTS ( \
                     SELECT 1 FROM messages m \
                     WHERE m.thread_id = t.id \
                       AND m.consolidate_eligible = 1 \
                       AND m.consolidated_at_ms IS NULL \
                       AND m.consolidation_attempts < ?1 \
                 ) \
                 ORDER BY COALESCE(t.last_user_turn_at_ms, t.created_at_ms) ASC"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(params![max_att], row_to_thread)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn fetch_unconsolidated_messages(
        &self,
        thread_id: &str,
        max_attempts: u32,
        limit: usize,
    ) -> Result<Vec<MessageRow>> {
        let tid = thread_id.to_string();
        let max_att = i64::from(max_attempts);
        let cap = limit.clamp(1, 500) as i64;
        self.with_reader(move |conn| {
            let sql = format!(
                "SELECT {MESSAGE_SELECT_COLS} FROM messages \
                 WHERE thread_id = ?1 \
                   AND consolidate_eligible = 1 \
                   AND consolidated_at_ms IS NULL \
                   AND consolidation_attempts < ?2 \
                 ORDER BY seq ASC \
                 LIMIT ?3"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(params![tid, max_att, cap], row_to_message)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn mark_messages_consolidated(
        &self,
        seqs: &[i64],
        consolidated_at_ms: i64,
        thread_id: &str,
        rolling_summary: Option<&str>,
    ) -> Result<usize> {
        let seqs = seqs.to_vec();
        let tid = thread_id.to_string();
        let summary = redact_opt(rolling_summary);
        self.with_writer(move |conn| {
            let tx = conn
                .transaction()
                .context("failed to start consolidation commit tx")?;
            let mut updated = 0usize;
            for chunk in seqs.chunks(250) {
                let placeholders = (2..=(chunk.len() + 1))
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "UPDATE messages \
                     SET consolidated_at_ms = ?1, consolidation_error = NULL \
                     WHERE seq IN ({placeholders})"
                );
                let mut values: Vec<i64> = Vec::with_capacity(chunk.len() + 1);
                values.push(consolidated_at_ms);
                values.extend_from_slice(chunk);
                updated += tx
                    .execute(&sql, params_from_iter(values))
                    .context("failed to mark messages consolidated")?;
            }
            if let Some(ref s) = summary {
                tx.execute(
                    "UPDATE threads SET rolling_summary = ?1 WHERE id = ?2",
                    params![s, tid],
                )
                .context("failed to update thread rolling_summary in consolidation tx")?;
            }
            tx.commit()
                .context("failed to commit consolidation watermark tx")?;
            Ok(updated)
        })
        .await
    }

    pub async fn record_consolidation_failure(&self, seqs: &[i64], error: &str) -> Result<usize> {
        if seqs.is_empty() {
            return Ok(0);
        }
        let seqs = seqs.to_vec();
        let err_clean = sanitize_error(error);
        self.with_writer(move |conn| {
            let tx = conn
                .transaction()
                .context("failed to start consolidation failure tx")?;
            let mut updated = 0usize;
            for chunk in seqs.chunks(250) {
                let placeholders = (2..=(chunk.len() + 1))
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "UPDATE messages \
                     SET consolidation_attempts = consolidation_attempts + 1, \
                         consolidation_error = ?1 \
                     WHERE seq IN ({placeholders})"
                );
                let mut params_vec: Vec<rusqlite::types::Value> =
                    Vec::with_capacity(chunk.len() + 1);
                params_vec.push(rusqlite::types::Value::Text(err_clean.clone()));
                for &s in chunk {
                    params_vec.push(rusqlite::types::Value::Integer(s));
                }
                updated += tx
                    .execute(&sql, params_from_iter(params_vec))
                    .context("failed to record consolidation failure")?;
            }
            tx.commit()
                .context("failed to commit consolidation failure tx")?;
            Ok(updated)
        })
        .await
    }

    pub async fn count_pending_memory_messages(&self, max_attempts: u32) -> Result<usize> {
        let max_att = i64::from(max_attempts);
        self.with_reader(move |conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM messages
                 WHERE consolidate_eligible = 1
                   AND consolidated_at_ms IS NULL
                   AND consolidation_attempts < ?1",
                params![max_att],
                |row| row.get(0),
            )?;
            Ok(count.max(0) as usize)
        })
        .await
    }

    pub async fn last_consolidated_at_ms(&self) -> Result<Option<i64>> {
        self.with_reader(|conn| {
            let latest: Option<i64> = conn.query_row(
                "SELECT MAX(consolidated_at_ms) FROM messages WHERE consolidated_at_ms IS NOT NULL",
                [],
                |row| row.get(0),
            )?;
            Ok(latest)
        })
        .await
    }

    // -------------------------------------------------------------------------
    // Background tasks
    // -------------------------------------------------------------------------

    pub async fn upsert_background_task(&self, task: BackgroundTaskRow) -> Result<()> {
        self.with_writer(move |conn| {
            let title = redact_opt(task.title.as_deref());
            let summary = redact_opt(task.summary.as_deref());
            let progress = redact_opt(task.progress.as_deref());
            let error = task.error.as_deref().map(sanitize_error);
            let steps_json = redact_opt(task.steps_json.as_deref());
            let output_tail = sanitize_tool_result(task.output_tail.as_deref());

            let kind = if task.kind.trim().is_empty() {
                "background"
            } else {
                task.kind.trim()
            };

            conn.execute(
                "INSERT INTO background_tasks (
                    task_id, title, status, kind, summary, progress, error,
                    steps_json, output_tail, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT(task_id) DO UPDATE SET
                    title = excluded.title,
                    status = excluded.status,
                    kind = excluded.kind,
                    summary = excluded.summary,
                    progress = excluded.progress,
                    error = excluded.error,
                    steps_json = excluded.steps_json,
                    output_tail = excluded.output_tail,
                    updated_at_ms = excluded.updated_at_ms",
                params![
                    task.task_id,
                    title,
                    task.status,
                    kind,
                    summary,
                    progress,
                    error,
                    steps_json,
                    output_tail,
                    task.created_at_ms,
                    task.updated_at_ms,
                ],
            )
            .context("failed to upsert background task")?;
            Ok(())
        })
        .await
    }

    pub async fn list_background_tasks(&self, limit: usize) -> Result<Vec<BackgroundTaskRow>> {
        let cap = limit.clamp(1, 500) as i64;
        self.with_reader(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT task_id, title, status, COALESCE(NULLIF(kind, ''), 'background'),
                        summary, progress, error, steps_json, output_tail,
                        created_at_ms, updated_at_ms
                 FROM background_tasks
                 ORDER BY updated_at_ms DESC
                 LIMIT ?1",
            )?;
            let rows = stmt
                .query_map(params![cap], row_to_background_task)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    // -------------------------------------------------------------------------
    // Lifecycle & migration helpers
    // -------------------------------------------------------------------------

    pub async fn recover_inflight_on_startup(&self) -> Result<StartupRecoveryReport> {
        let ts = now_ms();
        self.with_writer(move |conn| {
            let tx = conn
                .transaction()
                .context("failed to start startup recovery tx")?;
            let tool_calls_interrupted = tx
                .execute(
                    "UPDATE tool_calls
                     SET status = 'interrupted',
                         finished_at_ms = COALESCE(finished_at_ms, ?1),
                         duration_ms = COALESCE(duration_ms, MAX(0, ?1 - started_at_ms))
                     WHERE status IN ('running', 'waiting_approval')",
                    params![ts],
                )
                .context("failed to recover in-flight tool_calls")?;
            let background_tasks_interrupted = tx
                .execute(
                    "UPDATE background_tasks
                     SET status = 'interrupted',
                         updated_at_ms = ?1
                     WHERE status IN ('running', 'waiting_approval', 'queued')",
                    params![ts],
                )
                .context("failed to recover in-flight background_tasks")?;
            tx.commit().context("failed to commit startup recovery tx")?;
            Ok(StartupRecoveryReport {
                tool_calls_interrupted,
                background_tasks_interrupted,
            })
        })
        .await
    }

    pub async fn prune_expired_threads(&self, retention_days: u32, now_ms: i64) -> Result<usize> {
        if retention_days == 0 {
            return Ok(0);
        }
        let retention_ms = i64::from(retention_days).saturating_mul(86_400_000);
        let cutoff_ms = now_ms.saturating_sub(retention_ms);
        self.with_writer(move |conn| {
            let deleted = conn
                .execute(
                    "DELETE FROM threads
                     WHERE status = 'closed'
                       AND COALESCE(closed_at_ms, last_user_turn_at_ms, created_at_ms) < ?1",
                    params![cutoff_ms],
                )
                .context("failed to prune expired threads")?;
            let _: (i64, i64, i64) = conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .context("failed to checkpoint SQLite WAL")?;
            conn.execute_batch("PRAGMA optimize;")
                .context("failed to optimize SQLite DB")?;
            Ok(deleted)
        })
        .await
    }

    pub async fn checkpoint_and_optimize(&self) -> Result<()> {
        self.with_writer(|conn| {
            let _: (i64, i64, i64) = conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .context("failed to checkpoint SQLite WAL on shutdown")?;
            conn.execute_batch("PRAGMA optimize;")
                .context("failed to optimize SQLite DB on shutdown")?;
            Ok(())
        })
        .await
    }

    /// One-time idempotent import from legacy `voice_thread.json` when `threads` is still empty.
    pub async fn import_legacy_voice_thread_if_needed(
        &self,
        legacy_path: &Path,
    ) -> Result<Option<ThreadRow>> {
        let path = legacy_path.to_path_buf();
        self.with_writer(move |conn| {
            let existing_count: i64 =
                conn.query_row("SELECT COUNT(*) FROM threads", [], |row| row.get(0))?;
            if existing_count > 0 {
                return Ok(None);
            }
            let Some(rec) = load_voice_thread_record(&path) else {
                return Ok(None);
            };
            let id = format!("thr_{}", uuid::Uuid::new_v4().simple());
            let episode_id = format!("episode:thread:{id}");
            let created_ms = rec
                .created_at_epoch_sec
                .map(|s| s.saturating_mul(1000))
                .unwrap_or_else(now_ms);
            let last_compacted_ms = rec
                .last_compacted_at_epoch_sec
                .map(|s| s.saturating_mul(1000));
            let last_input = rec.last_input_tokens.min(i64::MAX as u64) as i64;

            conn.execute(
                "INSERT INTO threads (
                    id, opencode_session_id, status, episode_id, created_at_ms,
                    dialogue_turns, turns_since_compact, compaction_count,
                    last_compacted_at_ms, last_input_tokens
                 ) VALUES (?1, ?2, 'active', ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    id,
                    rec.thread_id,
                    episode_id,
                    created_ms,
                    i64::from(rec.turn_count),
                    i64::from(rec.turns_since_compact),
                    i64::from(rec.compaction_count),
                    last_compacted_ms,
                    last_input,
                ],
            )
            .context("failed to import legacy voice_thread.json row")?;

            let sql = format!("SELECT {THREAD_SELECT_COLS} FROM threads WHERE id = ?1");
            let imported = conn
                .query_row(&sql, params![id], row_to_thread)
                .context("failed to fetch imported legacy thread")?;
            Ok(Some(imported))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{save_voice_thread_record, VoiceThreadRecord, HEAD_TAIL_TRUNCATED_SEP};
    use tempfile::TempDir;

    fn sample_message(id: &str, thread_id: &str, role: &str, content: &str, ts: i64) -> NewMessage {
        NewMessage {
            id: id.to_string(),
            thread_id: thread_id.to_string(),
            turn_id: Some("turn-1".to_string()),
            role: role.to_string(),
            kind: Some("chat".to_string()),
            channel: Some("voice_realtime".to_string()),
            content: content.to_string(),
            reasoning_summary: None,
            choices_json: None,
            task_ref_json: None,
            interrupted: false,
            latency_json: None,
            created_at_ms: ts,
            consolidate_eligible: true,
        }
    }

    #[tokio::test]
    async fn wal_fts5_cyrillic_search_and_special_char_escaping() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("engram.db");
        let db = ConversationDb::open(&db_path).unwrap();

        let mode: String = db
            .with_reader(|c| Ok(c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?))
            .await
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");

        let thr = db.create_thread(NewThread::new(1_700_000_000_000)).await.unwrap();
        db.insert_message(
            sample_message(
                "m1",
                &thr.id,
                "user",
                "Настрой освещение в гостиной и проверь температуру",
                1_700_000_001_000,
            ),
            Some(ThreadCounterBump {
                dialogue_turns_delta: 1,
                turns_since_compact_delta: 1,
                transcript_chars_delta: 50,
                last_user_turn_at_ms: Some(1_700_000_001_000),
                fallback_title: Some("Освещение гостиной".to_string()),
            }),
        )
        .await
        .unwrap();

        let hits = db.search_messages_fts("ОСВЕЩЕНИЕ гостиной", 10).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message_id, "m1");
        assert_eq!(hits[0].thread_title.as_deref(), Some("Освещение гостиной"));

        // Special FTS5 punctuation & operators must never error.
        for tricky in [
            r#"--- ::: """ *** ()"#,
            r#"освещение -температура: "NOT" OR (NEAR/3)*"#,
            "   ",
            "\"\"",
        ] {
            let res = db.search_messages_fts(tricky, 10).await;
            assert!(res.is_ok(), "FTS5 errored on tricky query {tricky:?}: {res:?}");
        }
    }

    #[tokio::test]
    async fn redacts_secrets_and_truncates_tool_payloads_on_write() {
        let dir = TempDir::new().unwrap();
        let db = ConversationDb::open(dir.path().join("engram.db")).unwrap();
        let thr = db.create_thread(NewThread::new(1000)).await.unwrap();

        let big_args = format!(
            "{{\"url\":\"https://alice:topsecret@example.com/x\",\"BARK_DEVICE_KEY\":\"bark-12345\",\"pad\":\"{}\"}}",
            "я".repeat(10_000)
        );
        let big_output = format!(
            "HEAD: REALTIME_API_KEY=rt-secret999 STATION_ESPHOME_NOISE_PSK=pskVal99 {} TAIL: exit=42",
            "Ж".repeat(20_000)
        );

        let tc_id = db
            .upsert_tool_call_start(NewToolCallStart {
                thread_id: thr.id.clone(),
                turn_id: Some("turn-sec".to_string()),
                message_seq: None,
                call_id: Some("call-1".to_string()),
                kind: Some("mcp".to_string()),
                name: "agent_browser".to_string(),
                args_json: Some(big_args),
                status: "running".to_string(),
                started_at_ms: 2000,
            })
            .await
            .unwrap();
        assert!(tc_id > 0);

        let finished = db
            .finish_tool_call(ToolCallFinish {
                thread_id: thr.id.clone(),
                turn_id: Some("turn-sec".to_string()),
                call_id: Some("call-1".to_string()),
                name: None,
                args_json: None,
                result_preview: Some(big_output),
                status: "completed".to_string(),
                finished_at_ms: 2350,
                duration_ms: None,
            })
            .await
            .unwrap();
        assert!(finished);

        let mut msg = sample_message(
            "m-sec",
            &thr.id,
            "assistant",
            "Done with Bearer supersecret12345 and https://bob:pw999@host/api",
            2400,
        );
        msg.turn_id = Some("turn-sec".to_string());
        let seq = db.insert_message(msg, None).await.unwrap();
        let attached = db
            .attach_turn_tool_calls_to_message(&thr.id, "turn-sec", seq)
            .await
            .unwrap();
        assert_eq!(attached, 1);

        let page = db.list_thread_messages(&thr.id, None, 10).await.unwrap();
        assert_eq!(page.messages.len(), 1);
        assert!(!page.messages[0].message.content.contains("supersecret12345"));
        assert!(!page.messages[0].message.content.contains("pw999"));

        let tc = &page.messages[0].tool_calls[0];
        assert_eq!(tc.duration_ms, Some(350));
        let stored_args = tc.args_json.as_deref().unwrap();
        assert!(stored_args.len() <= TOOL_ARGS_MAX_BYTES);
        assert!(!stored_args.contains("topsecret"));
        assert!(!stored_args.contains("bark-12345"));

        let stored_res = tc.result_preview.as_deref().unwrap();
        assert!(stored_res.len() <= TOOL_RESULT_HEAD_BYTES + TOOL_RESULT_TAIL_BYTES);
        assert!(!stored_res.contains("rt-secret999"));
        assert!(!stored_res.contains("pskVal99"));
        assert!(stored_res.contains(HEAD_TAIL_TRUNCATED_SEP));
        assert!(stored_res.ends_with("TAIL: exit=42"));
    }

    #[tokio::test]
    async fn startup_recovery_and_consolidation_watermarks_and_prune() {
        let dir = TempDir::new().unwrap();
        let db = ConversationDb::open(dir.path().join("engram.db")).unwrap();
        let thr = db.create_thread(NewThread::new(10_000)).await.unwrap();

        db.upsert_tool_call_start(NewToolCallStart {
            thread_id: thr.id.clone(),
            turn_id: Some("turn-crash".to_string()),
            message_seq: None,
            call_id: Some("call-crash".to_string()),
            kind: Some("mcp".to_string()),
            name: "media_play".to_string(),
            args_json: None,
            status: "running".to_string(),
            started_at_ms: 10_100,
        })
        .await
        .unwrap();
        db.upsert_background_task(BackgroundTaskRow {
            task_id: "bg-1".to_string(),
            title: Some("Long task".to_string()),
            status: "running".to_string(),
            kind: "background".to_string(),
            summary: None,
            progress: Some("step 1".to_string()),
            error: None,
            steps_json: None,
            output_tail: None,
            created_at_ms: 10_000,
            updated_at_ms: 10_200,
        })
        .await
        .unwrap();

        let rec = db.recover_inflight_on_startup().await.unwrap();
        assert_eq!(rec.tool_calls_interrupted, 1);
        assert_eq!(rec.background_tasks_interrupted, 1);
        let tasks = db.list_background_tasks(10).await.unwrap();
        assert_eq!(tasks[0].status, "interrupted");

        // Consolidation failure/retry & transactional commit watermark
        let seq1 = db
            .insert_message(sample_message("c1", &thr.id, "user", "Люблю джаз", 20_000), None)
            .await
            .unwrap();
        let seq2 = db
            .insert_message(sample_message("c2", &thr.id, "assistant", "Запомнил про джаз", 20_500), None)
            .await
            .unwrap();
        assert_eq!(db.count_pending_memory_messages(3).await.unwrap(), 2);

        // Simulate 2 failures -> still retryable (< 3)
        db.record_consolidation_failure(&[seq1, seq2], "timeout DASHSCOPE_API_KEY=leak123")
            .await
            .unwrap();
        db.record_consolidation_failure(&[seq1, seq2], "bad json")
            .await
            .unwrap();
        let pending = db.fetch_unconsolidated_messages(&thr.id, 3, 10).await.unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].consolidation_attempts, 2);

        // Commit consolidation atomically with rolling summary
        db.mark_messages_consolidated(&[seq1, seq2], 25_000, &thr.id, Some("Владелец любит джаз."))
            .await
            .unwrap();
        assert_eq!(db.count_pending_memory_messages(3).await.unwrap(), 0);
        let updated_thr = db.get_thread(&thr.id).await.unwrap().unwrap();
        assert_eq!(
            updated_thr.rolling_summary.as_deref(),
            Some("Владелец любит джаз.")
        );

        // Poison row exceeding max_attempts=3 is skipped
        let seq3 = db
            .insert_message(sample_message("c3", &thr.id, "user", "poison turn", 30_000), None)
            .await
            .unwrap();
        for _ in 0..3 {
            db.record_consolidation_failure(&[seq3], "timeout").await.unwrap();
        }
        assert_eq!(db.count_pending_memory_messages(3).await.unwrap(), 0);

        // Hand-off turn pairs & retention prune (with FTS5 cascade check)
        let pairs = db.get_last_turn_pairs(&thr.id, 2).await.unwrap();
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].user_content, "Люблю джаз");
        assert_eq!(pairs[0].assistant_content, "Запомнил про джаз");

        db.close_thread(&thr.id, "idle_accumulated", None, 40_000)
            .await
            .unwrap();
        let pruned = db
            .prune_expired_threads(1, 40_000 + 2 * 86_400_000)
            .await
            .unwrap();
        assert_eq!(pruned, 1);
        assert!(db.search_messages_fts("джаз", 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn imports_legacy_voice_thread_once_idempotently() {
        let dir = TempDir::new().unwrap();
        let legacy_file = dir.path().join("voice_thread.json");
        let mut legacy = VoiceThreadRecord::new("ses-legacy-99", 1_750_000_000);
        legacy.turn_count = 7;
        legacy.turns_since_compact = 3;
        legacy.compaction_count = 1;
        legacy.last_input_tokens = 42_000;
        legacy.last_compacted_at_epoch_sec = Some(1_750_001_000);
        save_voice_thread_record(&legacy_file, &legacy).unwrap();

        let db = ConversationDb::open(dir.path().join("engram.db")).unwrap();
        let imported = db
            .import_legacy_voice_thread_if_needed(&legacy_file)
            .await
            .unwrap()
            .expect("should import legacy record");
        assert_eq!(imported.opencode_session_id.as_deref(), Some("ses-legacy-99"));
        assert_eq!(imported.dialogue_turns, 7);
        assert_eq!(imported.turns_since_compact, 3);
        assert_eq!(imported.compaction_count, 1);
        assert_eq!(imported.last_input_tokens, 42_000);
        assert_eq!(imported.created_at_ms, 1_750_000_000_000);
        assert_eq!(imported.last_compacted_at_ms, Some(1_750_001_000_000));

        // Second invocation must be a no-op.
        assert!(db
            .import_legacy_voice_thread_if_needed(&legacy_file)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn get_last_turn_pairs_filters_non_dialogue_and_fts_matches_reasoning_without_bracket_collision() {
        let dir = TempDir::new().unwrap();
        let db = ConversationDb::open(dir.path().join("engram.db")).unwrap();
        let thr = db.create_thread(NewThread::new(1_000)).await.unwrap();

        // Eligible dialogue pair
        db.insert_message(sample_message("d-u1", &thr.id, "user", "Настрой свет", 2_000), None)
            .await
            .unwrap();
        let mut asst = sample_message(
            "d-a1",
            &thr.id,
            "assistant",
            "Готово, токен [REDACTED] скрыт в массиве [1, 2]",
            2_500,
        );
        asst.reasoning_summary = Some("Проверил уникальный датчик освещённости в спальне".to_string());
        db.insert_message(asst, None).await.unwrap();

        // Non-dialogue local command + closing ack + notification (consolidate_eligible = false)
        let mut local_cmd = sample_message("nd-u", &thr.id, "user", "пауза", 3_000);
        local_cmd.kind = Some("local_command".to_string());
        local_cmd.consolidate_eligible = false;
        db.insert_message(local_cmd, None).await.unwrap();

        let mut notice = sample_message("nd-a", &thr.id, "assistant", "Фоновая задача готова", 3_500);
        notice.kind = Some("system_notice".to_string());
        notice.consolidate_eligible = false;
        db.insert_message(notice, None).await.unwrap();

        // get_last_turn_pairs MUST ignore consolidate_eligible = 0 rows.
        let pairs = db.get_last_turn_pairs(&thr.id, 4).await.unwrap();
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].user_content, "Настрой свет");
        assert!(pairs[0].assistant_content.contains("[REDACTED]"));

        // FTS5 search matches reasoning_summary and uses PUA markers instead of '[' / ']'.
        let reasoning_hits = db.search_messages_fts("освещённости", 10).await.unwrap();
        assert_eq!(reasoning_hits.len(), 1);
        assert_eq!(reasoning_hits[0].message_id, "d-a1");
        assert!(
            reasoning_hits[0].snippet.contains('\u{E000}')
                && reasoning_hits[0].snippet.contains('\u{E001}'),
            "expected PUA highlight markers in reasoning snippet: {:?}",
            reasoning_hits[0].snippet
        );

        let content_hits = db.search_messages_fts("скрыт", 10).await.unwrap();
        assert_eq!(content_hits.len(), 1);
        assert!(content_hits[0].snippet.contains("[REDACTED]"));
        assert!(content_hits[0].snippet.contains("\u{E000}скрыт\u{E001}"));
    }

    #[tokio::test]
    async fn migrates_v1_background_tasks_kind_and_persists_assistant_work() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("legacy_v1.db");

        // Create a legacy v1 SQLite database without background_tasks.kind
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE background_tasks (
                    task_id TEXT PRIMARY KEY,
                    title TEXT,
                    status TEXT NOT NULL,
                    summary TEXT,
                    progress TEXT,
                    error TEXT,
                    steps_json TEXT,
                    output_tail TEXT,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );
                INSERT INTO background_tasks (task_id, title, status, created_at_ms, updated_at_ms)
                VALUES ('legacy-1', 'Legacy task', 'completed', 1000, 2000);
                PRAGMA user_version = 1;",
            )
            .unwrap();
        }

        let db = ConversationDb::open(&db_path).unwrap();
        let migrated = db.list_background_tasks(10).await.unwrap();
        assert_eq!(migrated.len(), 1);
        assert_eq!(migrated[0].task_id, "legacy-1");
        assert_eq!(migrated[0].kind, "background");

        // Upsert an assistant_work task and verify kind persists cleanly
        db.upsert_background_task(BackgroundTaskRow {
            task_id: "aw-1".to_string(),
            title: Some("Открыть кота".to_string()),
            status: "running".to_string(),
            kind: "assistant_work".to_string(),
            summary: None,
            progress: Some("Открываю...".to_string()),
            error: None,
            steps_json: None,
            output_tail: None,
            created_at_ms: 3000,
            updated_at_ms: 3100,
        })
        .await
        .unwrap();

        let rows = db.list_background_tasks(10).await.unwrap();
        let aw = rows.iter().find(|r| r.task_id == "aw-1").unwrap();
        assert_eq!(aw.kind, "assistant_work");
    }
}
