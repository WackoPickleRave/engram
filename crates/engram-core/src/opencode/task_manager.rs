use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::db::{BackgroundTaskRow, ConversationDb, NewMessage};
use crate::dialogue::fsm::ResponseAudioTarget;
use crate::opencode::client::{
    describe_started_item, OpenCodeClient, PromptDelivery, PromptOptions, ThreadTokenUsage,
    ToolCallEvent, AGENT_WORKER,
};
use crate::state::{
    background_task_record_from_row, complete_thinking_step, iso_utc, tail_utf8_bytes,
    truncate_utf8_bytes, unix_ms_now, BackgroundTaskRecord, StateStore, TaskEventRef,
    ThinkingStep, ThinkingStepKind, ThinkingStepStatus, TranscriptKind, MAX_TASK_STEPS,
    TASK_KIND_BACKGROUND,
};

pub const WORKER_INSTRUCTIONS: &str = "Выполни делегированную задачу автономно и без лишних шагов. \
    НЕ пиши промежуточный текст или комментарии до вызова инструментов — сразу вызывай инструменты и пиши текст только в финальном ответе. \
    Для быстрого поиска информации, новостей, RSS и справок (только чтение) можно использовать webfetch; \
    для музыки, сайтов с авторизацией, мессенджеров, кликов, обхода 403/JS и явных просьб открыть сайт \
    используй agent-browser в общем видимом браузере (noVNC). Не утверждай, что открывал браузер, если данные получены через webfetch. \
    После открытия URL/вкладки (особенно прямой картинки .jpg/.png/cataas.com/cat) ответ (empty page) от snapshot -c \
    нормален для сырого медиа без DOM-текста. Не запускай agent-browser screenshot только ради проверки загрузки \
    (может зависнуть на 30 с на Xtigervnc/DRI3) — проверь через agent-browser tab list (показывает заголовок и размеры вроде cat (960×1280) за ~0.5 с) и сразу завершай. \
    При запуске музыки или звука через agent-browser убедись, что воспроизведение реально началось (кнопка Pause или audio_active: true; если плеер перекрыт оверлеем или баннером — закрой его), \
    и вызывай media_play_browser_audio(action=\"start\") БЕЗ параметра url. Если вернулось audio_active: true, звук подтверждён — не добавляй оговорок вроде «сам звук я не проверяла». \
    В финальном ответе СРАЗУ переходи к конкретному результату, фактам, заголовкам или итогам на русском языке \
    (до 1500 символов) — без мета-комментариев про cookie-баннеры, загрузку страниц, DOM, браузер или процесс поиска. \
    Если для продолжения обязательно нужно решение или уточнение владельца (например, вход в аккаунт или выбор варианта), \
    начни финальный ответ строго с префикса [ASK_USER] и одного короткого вопроса на русском.";

pub const PRIMARY_WORKER_IDLE_TTL: Duration = Duration::from_secs(15 * 60);
pub const PRIMARY_WORKER_MAX_TOKENS: u64 = 45_000;
pub const RESULT_SUMMARY_MAX_CHARS: usize = 1_500;
const RECENT_DIALOGUE_MAX_BYTES: usize = 600;
const RECENT_DIALOGUE_MSG_MAX_BYTES: usize = 200;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WorkerDelegationMode {
    #[default]
    New,
    FollowUp,
}

#[derive(Debug, Clone)]
pub struct SpawnTaskOptions {
    pub cwd: Option<String>,
    pub audio_target: ResponseAudioTarget,
    pub mode: WorkerDelegationMode,
    pub kind: String,
}

impl Default for SpawnTaskOptions {
    fn default() -> Self {
        Self {
            cwd: None,
            audio_target: ResponseAudioTarget::Station,
            mode: WorkerDelegationMode::New,
            kind: TASK_KIND_BACKGROUND.to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TaskCompletionPayload {
    pub task_id: String,
    pub title: String,
    pub status: String,
    pub summary: String,
    pub audio_target: ResponseAudioTarget,
    pub is_media_playback: bool,
    pub ask_user: bool,
    pub approval_id: Option<String>,
    pub approval_action: Option<String>,
    pub steps: Vec<ThinkingStep>,
    pub reasoning_summary: Option<String>,
    pub duration_ms: Option<f64>,
}

pub type NotifyCallback = Arc<dyn Fn(&str, &str, &str, &str) + Send + Sync>;
pub type TargetedNotifyCallback =
    Arc<dyn Fn(&str, &str, &str, &str, ResponseAudioTarget) + Send + Sync>;
pub type CompletionNotifyCallback = Arc<dyn Fn(TaskCompletionPayload) + Send + Sync>;
pub type SilentCompletionCallback = Arc<dyn Fn(TaskCompletionPayload) + Send + Sync>;
pub type ActiveCountChangedCallback = Arc<dyn Fn(usize) + Send + Sync>;

const DB_STREAM_THROTTLE: Duration = Duration::from_secs(2);
const ACTIVE_TASKS_RECENT_WINDOW_MS: i64 = 60_000;
const STATUS_MAX_STEPS: usize = 8;
const STATUS_OUTPUT_TAIL_BYTES: usize = 600;
const REASONING_MAX_BYTES: usize = 8192;
const DEFAULT_COMPLETED_SUMMARY: &str = "Задача успешно выполнена.";

fn is_substantive_task_summary(summary: Option<&str>) -> bool {
    let Some(raw) = summary.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if raw == DEFAULT_COMPLETED_SUMMARY {
        return false;
    }
    raw.chars().filter(|c| c.is_alphanumeric()).count() >= 4
}

fn is_consolidate_eligible_task_event(
    status: &str,
    is_media_playback: bool,
    summary: Option<&str>,
) -> bool {
    status == "completed" && !is_media_playback && is_substantive_task_summary(summary)
}

#[derive(Debug, Clone)]
pub struct TasksPage {
    pub tasks: Vec<BackgroundTaskRecord>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTaskSummary {
    pub task_id: String,
    pub title: String,
    pub status: String,
    pub current_step: Option<String>,
    pub elapsed_sec: u64,
    pub summary: Option<String>,
}

// shortcut: media worker detection uses tool-call match plus keyword fallback, upgrade to explicit task category on task_spawn if more silent categories are added
fn is_media_playback_tool(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("media_play_browser_audio")
        || lower.contains("media_search_and_play")
        || lower.contains("media_play_url")
}

fn is_browser_audio_tool(name: &str) -> bool {
    name.to_ascii_lowercase().contains("media_play_browser_audio")
}

fn extract_browser_audio_active_from_result(preview: &str) -> Option<bool> {
    if let Ok(val) = serde_json::from_str::<Value>(preview) {
        if let Some(active) = val
            .get("audio_active")
            .and_then(Value::as_bool)
            .or_else(|| val.pointer("/bridge/audio_active").and_then(Value::as_bool))
        {
            return Some(active);
        }
        if val.get("action").and_then(Value::as_str) == Some("stop") {
            return Some(false);
        }
        if val.get("ok") == Some(&Value::Bool(false)) {
            return Some(false);
        }
    }
    let compact: String = preview.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.contains("\"audio_active\":true") {
        Some(true)
    } else if compact.contains("\"audio_active\":false") {
        Some(false)
    } else {
        None
    }
}

fn is_media_playback_intent(title: &str, prompt: &str) -> bool {
    let combined = format!("{title} {prompt}").to_lowercase();
    const PATTERNS: &[&str] = &[
        "media_play_browser_audio",
        "media_search_and_play",
        "media_play_url",
        "youtube music",
        "music.youtube.com",
        "music.yandex.ru",
        "яндекс музык",
        "vk музык",
        "включи музык",
        "поставь музык",
        "включи трек",
        "включи песню",
        "включи радио",
        "включи альбом",
        "включи плейлист",
        "play music",
        "browser audio",
    ];
    PATTERNS.iter().any(|p| combined.contains(p))
}

fn extract_ask_user_question(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let rest = trimmed
        .strip_prefix("[ASK_USER]")
        .or_else(|| trimmed.strip_prefix("[ask_user]"))?;
    let cleaned = rest
        .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '-' | '—'))
        .trim();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.chars().take(RESULT_SUMMARY_MAX_CHARS).collect())
    }
}

#[derive(Clone)]
struct PrimaryWorkerSession {
    session_id: String,
    dialogue_thread_id: Option<String>,
    last_active_at: Instant,
    last_context_tokens: u64,
    last_dialogue_seq: i64,
}

#[derive(Clone)]
struct WorkerRuntime {
    task_id: String,
    title: String,
    prompt: String,
    cwd: Option<String>,
    audio_target: ResponseAudioTarget,
    mode: WorkerDelegationMode,
    kind: String,
    is_primary: bool,
    session_id: Option<String>,
    turn_id: Option<String>,
    status: String,
    output_chunks: Vec<String>,
    current_output_msg_id: Option<String>,
    progress: String,
    summary: String,
    error: Option<String>,
    current_step: Option<String>,
    reasoning_preview: String,
    reasoning_step_has_delta: bool,
    steps: Vec<ThinkingStep>,
    output_tail: String,
    approval_id: Option<String>,
    created_at: String,
    updated_at: String,
    created_at_ms: i64,
    finished_at_ms: Option<i64>,
    is_media_playback: bool,
    used_browser_audio_tool: bool,
    last_db_sync_at: Option<Instant>,
}

impl WorkerRuntime {
    fn elapsed_sec(&self, now_ms: i64) -> u64 {
        let end_ms = self.finished_at_ms.unwrap_or(now_ms);
        ((end_ms - self.created_at_ms).max(0) / 1000) as u64
    }

    fn duration_ms(&self, now_ms: i64) -> f64 {
        let end_ms = self.finished_at_ms.unwrap_or(now_ms);
        (end_ms - self.created_at_ms).max(0) as f64
    }

    fn is_terminal(&self) -> bool {
        matches!(self.status.as_str(), "completed" | "failed" | "cancelled")
    }

    fn append_reasoning(&mut self, chunk: &str) {
        if chunk.is_empty() || self.reasoning_preview.len() >= REASONING_MAX_BYTES {
            return;
        }
        let remaining = REASONING_MAX_BYTES.saturating_sub(self.reasoning_preview.len());
        if chunk.len() <= remaining {
            self.reasoning_preview.push_str(chunk);
        } else {
            self.reasoning_preview
                .push_str(&truncate_utf8_bytes(chunk, remaining));
        }
    }

    fn separate_reasoning_block(&mut self) {
        if !self.reasoning_preview.trim().is_empty()
            && !self.reasoning_preview.ends_with("\n\n")
            && self.reasoning_preview.len() + 2 <= REASONING_MAX_BYTES
        {
            self.reasoning_preview.push_str("\n\n");
        }
    }

    fn clean_reasoning_summary(&self) -> Option<String> {
        let trimmed = self.reasoning_preview.trim();
        (!trimmed.is_empty()).then(|| truncate_utf8_bytes(trimmed, REASONING_MAX_BYTES))
    }

    /// Move intermediate pre-tool or earlier-message text out of `output_chunks` into
    /// `reasoning_preview` so `summary` and `[ASK_USER]` only see the final assistant message.
    fn move_pending_output_to_reasoning(&mut self) {
        if self.output_chunks.is_empty() {
            return;
        }
        let pre = self.output_chunks.concat();
        let trimmed = pre.trim();
        if !trimmed.is_empty() {
            self.separate_reasoning_block();
            self.append_reasoning(trimmed);
        }
        if !self.output_tail.is_empty() && !self.output_tail.ends_with('\n') {
            self.output_tail.push('\n');
        }
        self.output_chunks.clear();
    }
}

struct TaskManagerInner {
    workers: HashMap<String, WorkerRuntime>,
    session_to_task: HashMap<String, String>,
    spawn_tasks: HashMap<String, JoinHandle<()>>,
    primary_worker: Option<PrimaryWorkerSession>,
    primary_worker_gen: u64,
    primary_reserved_task_id: Option<String>,
    overflow_reserved_task_id: Option<String>,
    on_notify: Option<NotifyCallback>,
    on_notify_targeted: Option<TargetedNotifyCallback>,
    on_notify_completion: Option<CompletionNotifyCallback>,
    on_silent_completion: Option<SilentCompletionCallback>,
}

impl TaskManagerInner {
    fn reap_stale_slot_reservations(&mut self) {
        if let Some(ref tid) = self.primary_reserved_task_id {
            if self.workers.get(tid).is_none_or(WorkerRuntime::is_terminal) {
                self.primary_reserved_task_id = None;
            }
        }
        if let Some(ref tid) = self.overflow_reserved_task_id {
            if self.workers.get(tid).is_none_or(WorkerRuntime::is_terminal) {
                self.overflow_reserved_task_id = None;
            }
        }
    }

    fn active_worker_count(&self) -> usize {
        self.workers
            .values()
            .filter(|w| w.status == "running" || w.status == "waiting_approval")
            .count()
    }

    fn release_task_slot(&mut self, task_id: &str) {
        if self.primary_reserved_task_id.as_deref() == Some(task_id) {
            self.primary_reserved_task_id = None;
        }
        if self.overflow_reserved_task_id.as_deref() == Some(task_id) {
            self.overflow_reserved_task_id = None;
        }
    }
}

pub struct BackgroundTaskManager {
    opencode: Arc<OpenCodeClient>,
    state: StateStore,
    db: Arc<std::sync::RwLock<Option<Arc<ConversationDb>>>>,
    db_tx: Arc<std::sync::RwLock<Option<mpsc::UnboundedSender<BackgroundTaskRow>>>>,
    suppress_task_event_transcript: Arc<AtomicBool>,
    suppress_task_event_fn:
        Arc<std::sync::RwLock<Option<Arc<dyn Fn() -> bool + Send + Sync>>>>,
    active_count: Arc<AtomicUsize>,
    on_active_count_changed: Arc<std::sync::RwLock<Option<ActiveCountChangedCallback>>>,
    inner: Arc<Mutex<TaskManagerInner>>,
}

impl BackgroundTaskManager {
    pub async fn new(
        opencode: Arc<OpenCodeClient>,
        state: StateStore,
        on_notify: Option<NotifyCallback>,
    ) -> Arc<Self> {
        let mgr = Arc::new(Self {
            opencode: Arc::clone(&opencode),
            state,
            db: Arc::new(std::sync::RwLock::new(None)),
            db_tx: Arc::new(std::sync::RwLock::new(None)),
            suppress_task_event_transcript: Arc::new(AtomicBool::new(false)),
            suppress_task_event_fn: Arc::new(std::sync::RwLock::new(None)),
            active_count: Arc::new(AtomicUsize::new(0)),
            on_active_count_changed: Arc::new(std::sync::RwLock::new(None)),
            inner: Arc::new(Mutex::new(TaskManagerInner {
                workers: HashMap::new(),
                session_to_task: HashMap::new(),
                spawn_tasks: HashMap::new(),
                primary_worker: None,
                primary_worker_gen: 0,
                primary_reserved_task_id: None,
                overflow_reserved_task_id: None,
                on_notify,
                on_notify_targeted: None,
                on_notify_completion: None,
                on_silent_completion: None,
            })),
        });

        let m1 = Arc::clone(&mgr);
        opencode
            .on_agent_delta(Arc::new(move |sid, turn_id, delta| {
                let m = Arc::clone(&m1);
                Box::pin(async move {
                    m.on_delta(&sid, turn_id.as_deref(), &delta).await;
                })
            }))
            .await;

        let m2 = Arc::clone(&mgr);
        opencode
            .on_tool_progress(Arc::new(move |sid, _turn_id, label| {
                let m = Arc::clone(&m2);
                Box::pin(async move {
                    m.on_tool_progress(&sid, &label).await;
                })
            }))
            .await;

        let m3 = Arc::clone(&mgr);
        opencode
            .on_turn_completed(Arc::new(move |sid, _turn_id, params| {
                let m = Arc::clone(&m3);
                Box::pin(async move {
                    m.on_turn_completed(&sid, &params).await;
                })
            }))
            .await;

        let m4 = Arc::clone(&mgr);
        opencode
            .on_disconnected(Arc::new(move |reason| {
                let m = Arc::clone(&m4);
                Box::pin(async move {
                    m.on_opencode_disconnected(&reason).await;
                })
            }))
            .await;

        let m5 = Arc::clone(&mgr);
        opencode
            .on_item_started(Arc::new(move |sid, _turn_id, item| {
                let m = Arc::clone(&m5);
                Box::pin(async move {
                    m.on_item_started(&sid, &item).await;
                })
            }))
            .await;

        let m6 = Arc::clone(&mgr);
        opencode
            .on_reasoning_delta(Arc::new(move |sid, _turn_id, delta| {
                let m = Arc::clone(&m6);
                Box::pin(async move {
                    m.on_reasoning_delta(&sid, &delta).await;
                })
            }))
            .await;

        let m7 = Arc::clone(&mgr);
        opencode
            .on_reasoning_completed(Arc::new(move |sid, _turn_id, summary| {
                let m = Arc::clone(&m7);
                Box::pin(async move {
                    m.on_reasoning_completed(&sid, &summary).await;
                })
            }))
            .await;

        let m8 = Arc::clone(&mgr);
        opencode
            .on_tool_completed(Arc::new(move |sid, _turn_id, name, summary| {
                let m = Arc::clone(&m8);
                Box::pin(async move {
                    m.on_tool_completed(&sid, &name, &summary).await;
                })
            }))
            .await;

        let m9 = Arc::clone(&mgr);
        opencode
            .on_command_output_delta(Arc::new(move |sid, _turn_id, delta| {
                let m = Arc::clone(&m9);
                Box::pin(async move {
                    m.on_command_output_delta(&sid, &delta).await;
                })
            }))
            .await;

        let m10 = Arc::clone(&mgr);
        opencode
            .on_token_usage(Arc::new(move |sid, _turn_id, usage| {
                let m = Arc::clone(&m10);
                Box::pin(async move {
                    m.on_token_usage(&sid, usage).await;
                })
            }))
            .await;

        let m11 = Arc::clone(&mgr);
        opencode
            .on_tool_call_event(Arc::new(move |sid, _turn_id, ev| {
                let m = Arc::clone(&m11);
                Box::pin(async move {
                    m.on_tool_call_event(&sid, ev).await;
                })
            }))
            .await;

        mgr
    }

    pub fn set_suppress_task_event_transcript(&self, suppress: bool) {
        self.suppress_task_event_transcript
            .store(suppress, Ordering::SeqCst);
    }

    pub fn set_suppress_task_event_fn(
        &self,
        check: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) {
        *self.suppress_task_event_fn.write().unwrap() = check;
    }

    pub fn set_active_count_changed(&self, cb: Option<ActiveCountChangedCallback>) {
        *self.on_active_count_changed.write().unwrap() = cb;
    }

    pub fn active_worker_count(&self) -> usize {
        self.active_count.load(Ordering::SeqCst)
    }

    pub fn has_active_tasks(&self) -> bool {
        self.active_count.load(Ordering::SeqCst) > 0
    }

    fn update_active_count(&self, count: usize) {
        let prev = self.active_count.swap(count, Ordering::SeqCst);
        if prev != count {
            if let Some(cb) = self.on_active_count_changed.read().unwrap().clone() {
                cb(count);
            }
        }
    }

    pub async fn primary_worker_session_id(&self) -> Option<String> {
        self.inner
            .lock()
            .await
            .primary_worker
            .as_ref()
            .map(|pw| pw.session_id.clone())
    }

    pub async fn reset_primary_worker(&self) {
        let old_sid = {
            let mut g = self.inner.lock().await;
            g.reap_stale_slot_reservations();
            g.primary_worker_gen = g.primary_worker_gen.wrapping_add(1);
            let taken = g.primary_worker.take().map(|pw| pw.session_id);
            // If the reserved primary task has already attached this session, detach without
            // deleting; its completion/cancel/fail path deletes the detached session once done.
            let attached_to_reserved = taken.as_deref().is_some_and(|sid| {
                g.primary_reserved_task_id
                    .as_deref()
                    .and_then(|tid| g.workers.get(tid))
                    .and_then(|w| w.session_id.as_deref())
                    == Some(sid)
            });
            if attached_to_reserved {
                None
            } else {
                taken
            }
        };
        if let Some(sid) = old_sid {
            self.spawn_delete_worker_session(sid);
        }
    }

    fn spawn_delete_worker_session(&self, session_id: String) {
        if !self.opencode.is_connected() {
            return;
        }
        let oc = Arc::clone(&self.opencode);
        tokio::spawn(async move {
            if let Err(err) = oc.delete_session(&session_id).await {
                debug!(session_id = %session_id, "Best-effort worker session delete skipped: {err}");
            }
        });
    }

    async fn on_token_usage(&self, session_id: &str, usage: ThreadTokenUsage) {
        let mut g = self.inner.lock().await;
        if let Some(pw) = g.primary_worker.as_mut() {
            if pw.session_id == session_id {
                // Track peak session context snapshot rather than summing repeated SSE callbacks.
                let step_ctx = usage
                    .last_input_tokens
                    .saturating_add(usage.last_cached_input_tokens)
                    .max(usage.last_total_tokens);
                pw.last_context_tokens = pw.last_context_tokens.max(step_ctx);
            }
        }
    }

    pub fn set_db(&self, db: Arc<ConversationDb>) {
        let (tx, mut rx) = mpsc::unbounded_channel::<BackgroundTaskRow>();
        let db_writer = Arc::clone(&db);
        tokio::spawn(async move {
            while let Some(row) = rx.recv().await {
                if let Err(err) = db_writer.upsert_background_task(row).await {
                    warn!("Failed to persist background task snapshot to SQLite: {err}");
                }
            }
        });
        *self.db.write().unwrap() = Some(db);
        *self.db_tx.write().unwrap() = Some(tx);
    }

    fn db(&self) -> Option<Arc<ConversationDb>> {
        self.db.read().unwrap().clone()
    }

    fn sync_store(&self, worker: &mut WorkerRuntime) {
        self.sync_store_with_db(worker, true);
    }

    fn sync_store_throttled(&self, worker: &mut WorkerRuntime) {
        self.sync_store_with_db(worker, false);
    }

    fn sync_store_with_db(&self, worker: &mut WorkerRuntime, immediate: bool) {
        worker.updated_at = iso_utc(None);
        if worker.reasoning_preview.len() > REASONING_MAX_BYTES {
            worker.reasoning_preview =
                truncate_utf8_bytes(&worker.reasoning_preview, REASONING_MAX_BYTES);
        }
        if worker.output_tail.len() > 1500 {
            worker.output_tail = tail_utf8_bytes(&worker.output_tail, 1500);
        }
        if worker.steps.len() > MAX_TASK_STEPS {
            let drain_count = worker.steps.len() - MAX_TASK_STEPS;
            worker.steps.drain(0..drain_count);
        }
        for step in &mut worker.steps {
            step.sanitize_bounds();
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        self.state.upsert_task(BackgroundTaskRecord {
            task_id: worker.task_id.clone(),
            title: worker.title.clone(),
            status: worker.status.clone(),
            kind: worker.kind.clone(),
            summary: worker.summary.clone(),
            progress: worker.progress.clone(),
            created_at: worker.created_at.clone(),
            updated_at: worker.updated_at.clone(),
            error: worker.error.clone(),
            current_step: worker.current_step.clone(),
            reasoning_preview: worker.clean_reasoning_summary(),
            steps: worker.steps.clone(),
            output_tail: if worker.output_tail.is_empty() {
                None
            } else {
                Some(worker.output_tail.clone())
            },
            approval_id: worker.approval_id.clone(),
            elapsed_sec: Some(worker.elapsed_sec(now_ms)),
        });

        let should_persist = immediate
            || worker
                .last_db_sync_at
                .is_none_or(|t| t.elapsed() >= DB_STREAM_THROTTLE);
        if should_persist {
            let tx_opt = self.db_tx.read().unwrap().clone();
            if let Some(tx) = tx_opt {
                worker.last_db_sync_at = Some(Instant::now());
                let steps_json = if worker.steps.is_empty() {
                    None
                } else {
                    serde_json::to_string(&worker.steps).ok()
                };
                // shortcut: worker reasoning_preview is not stored in SQLite background_tasks table (persisted on task_event.reasoning_summary in messages instead); add a column migration if TasksView history needs reasoning after restart
                let row = BackgroundTaskRow {
                    task_id: worker.task_id.clone(),
                    title: Some(worker.title.clone()),
                    status: worker.status.clone(),
                    kind: worker.kind.clone(),
                    summary: (!worker.summary.is_empty()).then(|| worker.summary.clone()),
                    progress: (!worker.progress.is_empty()).then(|| worker.progress.clone()),
                    error: worker.error.clone(),
                    steps_json,
                    output_tail: (!worker.output_tail.is_empty()).then(|| worker.output_tail.clone()),
                    created_at_ms: worker.created_at_ms,
                    updated_at_ms: chrono::Utc::now().timestamp_millis(),
                };
                let _ = tx.send(row);
            }
        }
    }

    fn emit_task_transcript(
        &self,
        task_id: &str,
        title: &str,
        status: &str,
        summary: Option<&str>,
        reasoning_summary: Option<&str>,
        consolidate_eligible: bool,
    ) {
        let suppressed = match self.suppress_task_event_fn.read().unwrap().as_ref() {
            Some(f) => f(),
            None => self.suppress_task_event_transcript.load(Ordering::SeqCst),
        };
        if suppressed {
            return;
        }
        let label = match status {
            "running" => format!("Фоновая задача запущена: {title}"),
            "waiting_approval" => format!("Задача «{title}» ждёт подтверждения"),
            "completed" => format!("Фоновая задача завершена: {title}"),
            "failed" => format!("Ошибка фоновой задачи: {title}"),
            "cancelled" => format!("Фоновая задача отменена: {title}"),
            _ => format!("Задача «{title}»: {status}"),
        };
        let clean_summary = summary
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_utf8_bytes(s, 600));
        let content = match (status, clean_summary.as_deref()) {
            ("completed", Some(s)) if is_substantive_task_summary(Some(s)) => {
                format!("{label} — {s}")
            }
            _ => label,
        };
        let clean_reasoning = reasoning_summary
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_utf8_bytes(s, REASONING_MAX_BYTES));
        let task_ref = TaskEventRef {
            task_id: task_id.to_string(),
            source: "opencode_task".to_string(),
            title: title.to_string(),
            status: status.to_string(),
            summary: clean_summary,
        };
        let msg_id = crate::state::new_message_id();
        let now_ms = chrono::Utc::now().timestamp_millis();
        self.state.add_event_transcript_with_meta(
            Some(msg_id.clone()),
            Some(now_ms),
            TranscriptKind::TaskEvent,
            content.clone(),
            task_ref.clone(),
            clean_reasoning.clone(),
        );
        if let Some(db) = self.db() {
            let task_ref_json = serde_json::to_string(&task_ref).ok();
            tokio::spawn(async move {
                if let Ok(Some(thread)) = db.get_active_thread().await {
                    let msg = NewMessage {
                        id: msg_id,
                        thread_id: thread.id,
                        turn_id: None,
                        role: "system".to_string(),
                        kind: Some("task_event".to_string()),
                        channel: Some("background_task".to_string()),
                        content,
                        reasoning_summary: clean_reasoning,
                        choices_json: None,
                        task_ref_json,
                        interrupted: false,
                        latency_json: None,
                        created_at_ms: now_ms,
                        consolidate_eligible,
                    };
                    if let Err(err) = db.insert_message(msg, None).await {
                        warn!("Failed to persist task_event message to SQLite: {err}");
                    }
                }
            });
        }
    }

    pub async fn set_targeted_notify(&self, cb: TargetedNotifyCallback) {
        self.inner.lock().await.on_notify_targeted = Some(cb);
    }

    pub async fn set_completion_notify(&self, cb: CompletionNotifyCallback) {
        self.inner.lock().await.on_notify_completion = Some(cb);
    }

    pub async fn set_silent_completion(&self, cb: SilentCompletionCallback) {
        self.inner.lock().await.on_silent_completion = Some(cb);
    }

    async fn emit_completion(&self, payload: TaskCompletionPayload) {
        let (completion_cb, targeted, legacy) = {
            let g = self.inner.lock().await;
            (
                g.on_notify_completion.clone(),
                g.on_notify_targeted.clone(),
                g.on_notify.clone(),
            )
        };
        if let Some(f) = completion_cb {
            f(payload);
        } else if let Some(f) = targeted {
            f(
                &payload.task_id,
                &payload.title,
                &payload.status,
                &payload.summary,
                payload.audio_target,
            );
        } else if let Some(f) = legacy {
            f(
                &payload.task_id,
                &payload.title,
                &payload.status,
                &payload.summary,
            );
        }
    }

    async fn emit_silent_completion(&self, payload: TaskCompletionPayload) {
        let cb = self.inner.lock().await.on_silent_completion.clone();
        if let Some(f) = cb {
            f(payload);
        }
    }

    pub async fn spawn(
        self: &Arc<Self>,
        title: &str,
        prompt: &str,
        cwd: Option<String>,
    ) -> Value {
        self.spawn_with_options(
            title,
            prompt,
            SpawnTaskOptions {
                cwd,
                audio_target: ResponseAudioTarget::Station,
                mode: WorkerDelegationMode::New,
                kind: TASK_KIND_BACKGROUND.to_string(),
            },
        )
        .await
    }

    pub async fn spawn_with_target(
        self: &Arc<Self>,
        title: &str,
        prompt: &str,
        cwd: Option<String>,
        audio_target: ResponseAudioTarget,
    ) -> Value {
        self.spawn_with_options(
            title,
            prompt,
            SpawnTaskOptions {
                cwd,
                audio_target,
                mode: WorkerDelegationMode::New,
                kind: TASK_KIND_BACKGROUND.to_string(),
            },
        )
        .await
    }

    pub async fn spawn_with_options(
        self: &Arc<Self>,
        title: &str,
        prompt: &str,
        opts: SpawnTaskOptions,
    ) -> Value {
        let task_id = format!("worker_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let clean_title = if title.trim().is_empty() {
            task_id.clone()
        } else {
            title.trim().to_string()
        };
        let task_kind = if opts.kind.trim().is_empty() {
            TASK_KIND_BACKGROUND.to_string()
        } else {
            opts.kind.trim().to_string()
        };
        let now = iso_utc(None);
        let now_ms = chrono::Utc::now().timestamp_millis();

        let status = {
            let mut g = self.inner.lock().await;
            g.reap_stale_slot_reservations();
            let is_primary = if g.primary_reserved_task_id.is_none() {
                g.primary_reserved_task_id = Some(task_id.clone());
                true
            } else if g.overflow_reserved_task_id.is_none() {
                g.overflow_reserved_task_id = Some(task_id.clone());
                false
            } else {
                return json!({
                    "ok": false,
                    "error": "worker_capacity_reached",
                    "message": "Уже выполняются две фоновые задачи, дождитесь завершения одной из них.",
                });
            };

            let mut worker = WorkerRuntime {
                task_id: task_id.clone(),
                title: clean_title.clone(),
                prompt: prompt.to_string(),
                cwd: opts.cwd,
                audio_target: opts.audio_target,
                mode: opts.mode,
                kind: task_kind,
                is_primary,
                session_id: None,
                turn_id: None,
                status: "running".to_string(),
                output_chunks: Vec::new(),
                current_output_msg_id: None,
                progress: "Запуск...".to_string(),
                summary: String::new(),
                error: None,
                current_step: Some("Запуск...".to_string()),
                reasoning_preview: String::new(),
                reasoning_step_has_delta: false,
                steps: Vec::new(),
                output_tail: String::new(),
                approval_id: None,
                created_at: now.clone(),
                updated_at: now,
                created_at_ms: now_ms,
                finished_at_ms: None,
                is_media_playback: is_media_playback_intent(&clean_title, prompt),
                used_browser_audio_tool: false,
                last_db_sync_at: None,
            };
            self.sync_store(&mut worker);
            let st = worker.status.clone();
            let kind_log = worker.kind.clone();
            g.workers.insert(task_id.clone(), worker);
            let active_now = g.active_worker_count();
            self.update_active_count(active_now);
            info!(
                target: "engram_core::opencode",
                task_id = %task_id,
                title = %clean_title,
                kind = %kind_log,
                primary = is_primary,
                active_workers = active_now,
                "Background worker spawned"
            );
            let this = Arc::clone(self);
            let tid = task_id.clone();
            let handle = tokio::spawn(async move {
                this.launch_worker(&tid).await;
            });
            g.spawn_tasks.insert(task_id.clone(), handle);
            st
        };

        self.emit_task_transcript(&task_id, &clean_title, "running", None, None, false);

        json!({
            "ok": true,
            "task_id": task_id,
            "title": clean_title,
            "status": status,
        })
    }

    async fn load_recent_dialogue_delta(
        &self,
        after_seq: i64,
    ) -> (Option<String>, Option<String>, i64) {
        let Some(db) = self.db() else {
            return (None, None, after_seq);
        };
        let Ok(Some(thread)) = db.get_active_thread().await else {
            return (None, None, after_seq);
        };
        let Ok(rows) = db.get_recent_messages_for_thread(&thread.id, 10).await else {
            return (Some(thread.id), None, after_seq);
        };
        let max_seq = rows
            .iter()
            .map(|r| r.message.seq)
            .max()
            .unwrap_or(after_seq)
            .max(after_seq);

        let mut lines_rev: Vec<String> = Vec::new();
        let mut used_bytes = 0usize;
        for row in rows.into_iter().rev() {
            if row.message.seq <= after_seq {
                break;
            }
            if lines_rev.len() >= 6 {
                break;
            }
            if !matches!(row.message.role.as_str(), "user" | "assistant") {
                continue;
            }
            if matches!(
                row.message.kind.as_deref(),
                Some("system_notice") | Some("task_event")
            ) {
                continue;
            }
            let text = row
                .message
                .content
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if text.is_empty() {
                continue;
            }
            let line = format!(
                "{}: {}",
                row.message.role,
                truncate_utf8_bytes(&text, RECENT_DIALOGUE_MSG_MAX_BYTES)
            );
            if used_bytes + line.len() > RECENT_DIALOGUE_MAX_BYTES && !lines_rev.is_empty() {
                break;
            }
            used_bytes += line.len() + 1;
            lines_rev.push(line);
        }
        if lines_rev.is_empty() {
            return (Some(thread.id), None, max_seq);
        }
        lines_rev.reverse();
        let block = format!(
            "[RECENT_DIALOGUE]\n{}\n[/RECENT_DIALOGUE]",
            lines_rev.join("\n")
        );
        (Some(thread.id), Some(block), max_seq)
    }

    fn format_worker_prompt(
        goal: &str,
        mode: WorkerDelegationMode,
        reused_session: bool,
        recent_dialogue: Option<&str>,
    ) -> String {
        let mut out = String::new();
        if let Some(delta) = recent_dialogue {
            out.push_str(delta);
            out.push_str("\n\n");
        }
        if reused_session && mode == WorkerDelegationMode::FollowUp {
            out.push_str("[FOLLOWUP] ");
        }
        out.push_str(goal.trim());
        out
    }

    async fn launch_worker(&self, task_id: &str) {
        let (title, prompt, cwd, mode, is_primary) = {
            let g = self.inner.lock().await;
            let Some(w) = g.workers.get(task_id) else {
                return;
            };
            (
                w.title.clone(),
                w.prompt.clone(),
                w.cwd.clone(),
                w.mode,
                w.is_primary,
            )
        };

        let current_thread_id = match self.db() {
            Some(db) => db
                .get_active_thread()
                .await
                .ok()
                .flatten()
                .map(|t| t.id),
            None => None,
        };

        let (reused_sid, last_dialogue_seq, retired_sid, launch_gen) = if is_primary {
            let mut g = self.inner.lock().await;
            let gen = g.primary_worker_gen;
            let rotate_reason = g.primary_worker.as_ref().and_then(|pw| {
                if pw.dialogue_thread_id != current_thread_id {
                    Some("dialogue_thread_changed")
                } else if pw.last_active_at.elapsed() > PRIMARY_WORKER_IDLE_TTL {
                    Some("idle_ttl_exceeded")
                } else if pw.last_context_tokens >= PRIMARY_WORKER_MAX_TOKENS {
                    Some("token_budget_exceeded")
                } else {
                    None
                }
            });
            if let Some(reason) = rotate_reason {
                let old = g.primary_worker.take().map(|pw| pw.session_id);
                info!(
                    task_id = %task_id,
                    reason,
                    old_session_id = old.as_deref().unwrap_or(""),
                    "Rotating dialogue-scoped primary_worker OpenCode session"
                );
                (None, 0, old, gen)
            } else if let Some(pw) = g.primary_worker.as_mut() {
                pw.last_active_at = Instant::now();
                let sid = pw.session_id.clone();
                let seq = pw.last_dialogue_seq;
                if let Some(w) = g.workers.get_mut(task_id) {
                    w.session_id = Some(sid.clone());
                }
                (Some(sid), seq, None, gen)
            } else {
                (None, 0, None, gen)
            }
        } else {
            (None, 0, None, 0)
        };

        if let Some(old_sid) = retired_sid {
            self.spawn_delete_worker_session(old_sid);
        }

        let (resolved_thread_id, recent_dialogue, max_dialogue_seq) =
            self.load_recent_dialogue_delta(last_dialogue_seq).await;
        let effective_thread_id = resolved_thread_id.or(current_thread_id);

        let (mut session_id, mut reused_session) = match reused_sid {
            Some(sid) => (sid, true),
            None => {
                match self
                    .opencode
                    .create_session_with_agent(
                        WORKER_INSTRUCTIONS,
                        cwd.as_deref(),
                        Some(&title),
                        Some(AGENT_WORKER),
                    )
                    .await
                {
                    Ok(sid) => (sid, false),
                    Err(err) => {
                        self.mark_launch_failed(task_id, &err.to_string()).await;
                        return;
                    }
                }
            }
        };

        {
            let mut g = self.inner.lock().await;
            let Some(w) = g.workers.get_mut(task_id) else {
                drop(g);
                if !reused_session {
                    self.spawn_delete_worker_session(session_id);
                }
                return;
            };
            if w.status == "cancelled" {
                g.spawn_tasks.remove(task_id);
                g.release_task_slot(task_id);
                self.update_active_count(g.active_worker_count());
                drop(g);
                if !reused_session {
                    self.spawn_delete_worker_session(session_id);
                }
                return;
            }
            w.session_id = Some(session_id.clone());
            w.progress = "Выполняется в фоне".to_string();
            self.sync_store(w);
            g.session_to_task
                .insert(session_id.clone(), task_id.to_string());
            if is_primary && g.primary_worker_gen == launch_gen {
                if reused_session {
                    if let Some(pw) = g.primary_worker.as_mut() {
                        pw.last_active_at = Instant::now();
                        pw.last_dialogue_seq = max_dialogue_seq;
                    }
                } else {
                    g.primary_worker = Some(PrimaryWorkerSession {
                        session_id: session_id.clone(),
                        dialogue_thread_id: effective_thread_id.clone(),
                        last_active_at: Instant::now(),
                        last_context_tokens: 0,
                        last_dialogue_seq: max_dialogue_seq,
                    });
                }
            }
        }

        let effective_prompt = Self::format_worker_prompt(
            &prompt,
            mode,
            reused_session,
            recent_dialogue.as_deref(),
        );
        let opts = PromptOptions {
            delivery: PromptDelivery::Queue,
            model: None,
            system: Some(WORKER_INSTRUCTIONS.to_string()),
            ..Default::default()
        };

        let mut send_res = self
            .opencode
            .send_prompt(&session_id, &effective_prompt, opts.clone())
            .await;

        // If a reused primary_worker session was evicted server-side, rotate once transparently.
        if send_res.is_err() && is_primary && reused_session {
            warn!(
                task_id = %task_id,
                stale_session_id = %session_id,
                "Reused primary_worker session failed send_prompt; rotating to a fresh session"
            );
            let stale_sid = session_id.clone();
            match self
                .opencode
                .create_session_with_agent(
                    WORKER_INSTRUCTIONS,
                    cwd.as_deref(),
                    Some(&title),
                    Some(AGENT_WORKER),
                )
                .await
            {
                Ok(fresh_sid) => {
                    // Fresh replacement session has no prior history; reload recent dialogue from seq = 0.
                    let (retry_thread_id, retry_recent_dialogue, retry_max_seq) =
                        self.load_recent_dialogue_delta(0).await;
                    let retry_effective_thread_id = retry_thread_id.or(effective_thread_id);
                    {
                        let mut g = self.inner.lock().await;
                        if g.session_to_task.get(&stale_sid).map(String::as_str) == Some(task_id) {
                            g.session_to_task.remove(&stale_sid);
                        }
                        if let Some(w) = g.workers.get_mut(task_id) {
                            if w.status == "cancelled" {
                                g.spawn_tasks.remove(task_id);
                                g.release_task_slot(task_id);
                                self.update_active_count(g.active_worker_count());
                                drop(g);
                                self.spawn_delete_worker_session(fresh_sid);
                                return;
                            }
                            w.session_id = Some(fresh_sid.clone());
                            self.sync_store(w);
                        }
                        g.session_to_task
                            .insert(fresh_sid.clone(), task_id.to_string());
                        if g.primary_worker_gen == launch_gen {
                            g.primary_worker = Some(PrimaryWorkerSession {
                                session_id: fresh_sid.clone(),
                                dialogue_thread_id: retry_effective_thread_id,
                                last_active_at: Instant::now(),
                                last_context_tokens: 0,
                                last_dialogue_seq: retry_max_seq,
                            });
                        }
                    }
                    session_id = fresh_sid;
                    reused_session = false;
                    let retry_prompt = Self::format_worker_prompt(
                        &prompt,
                        mode,
                        reused_session,
                        retry_recent_dialogue.as_deref(),
                    );
                    send_res = self
                        .opencode
                        .send_prompt(&session_id, &retry_prompt, opts)
                        .await;
                }
                Err(create_err) => {
                    send_res = Err(create_err);
                }
            }
        }

        match send_res {
            Ok(turn_id) => {
                let mut g = self.inner.lock().await;
                if let Some(w) = g.workers.get_mut(task_id) {
                    w.turn_id = Some(turn_id);
                    self.sync_store(w);
                }
                g.spawn_tasks.remove(task_id);
            }
            Err(err) => {
                self.mark_launch_failed(task_id, &err.to_string()).await;
            }
        }
    }

    async fn mark_launch_failed(&self, task_id: &str, err_msg: &str) {
        let (payload, delete_sid) = {
            let mut g = self.inner.lock().await;
            g.spawn_tasks.remove(task_id);
            g.release_task_slot(task_id);
            let Some(w) = g.workers.get_mut(task_id) else {
                self.update_active_count(g.active_worker_count());
                return;
            };
            let finished_ms = chrono::Utc::now().timestamp_millis();
            w.status = "failed".to_string();
            w.finished_at_ms = Some(finished_ms);
            w.error = Some(err_msg.to_string());
            w.progress = "Ошибка запуска".to_string();
            w.current_step = Some("Ошибка запуска".to_string());
            w.approval_id = None;
            w.summary = format!("Не удалось запустить задачу: {err_msg}");
            self.sync_store(w);
            let sid = w.session_id.clone();
            let is_primary = w.is_primary;
            let payload = TaskCompletionPayload {
                task_id: w.task_id.clone(),
                title: w.title.clone(),
                status: "failed".to_string(),
                summary: w.summary.clone(),
                audio_target: w.audio_target,
                is_media_playback: w.is_media_playback,
                ask_user: false,
                approval_id: None,
                approval_action: None,
                steps: w.steps.clone(),
                reasoning_summary: w.clean_reasoning_summary(),
                duration_ms: Some(w.duration_ms(finished_ms)),
            };
            let mut delete_sid = None;
            if let Some(ref s) = sid {
                if g.session_to_task.get(s).map(String::as_str) == Some(task_id) {
                    g.session_to_task.remove(s);
                }
                if is_primary
                    && g.primary_worker
                        .as_ref()
                        .is_some_and(|pw| pw.session_id == *s)
                {
                    g.primary_worker = None;
                }
                delete_sid = Some(s.clone());
            }
            let active_now = g.active_worker_count();
            self.update_active_count(active_now);
            info!(
                target: "engram_core::opencode",
                task_id = %payload.task_id,
                error = %err_msg,
                active_workers = active_now,
                "Background worker failed to launch"
            );
            (payload, delete_sid)
        };
        if let Some(sid) = delete_sid {
            self.spawn_delete_worker_session(sid);
        }
        self.emit_task_transcript(
            &payload.task_id,
            &payload.title,
            "failed",
            Some(&payload.summary),
            payload.reasoning_summary.as_deref(),
            false,
        );
        self.emit_completion(payload).await;
    }

    pub fn list_tasks(&self, include_completed: bool) -> Vec<BackgroundTaskRecord> {
        self.list_tasks_with_step_cap(include_completed, STATUS_MAX_STEPS)
    }

    fn list_tasks_with_step_cap(
        &self,
        include_completed: bool,
        max_steps: usize,
    ) -> Vec<BackgroundTaskRecord> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut records = self.state.list_tasks(include_completed);
        let workers_guard = self.inner.try_lock().ok();
        for rec in &mut records {
            if let Some(w) = workers_guard
                .as_ref()
                .and_then(|g| g.workers.get(&rec.task_id))
            {
                rec.current_step = w.current_step.clone();
                rec.steps = w
                    .steps
                    .iter()
                    .rev()
                    .take(max_steps)
                    .rev()
                    .cloned()
                    .collect();
                rec.output_tail = (!w.output_tail.is_empty())
                    .then(|| tail_utf8_bytes(&w.output_tail, STATUS_OUTPUT_TAIL_BYTES));
                rec.elapsed_sec = Some(w.elapsed_sec(now_ms));
            } else {
                if rec.steps.len() > max_steps {
                    let keep_from = rec.steps.len() - max_steps;
                    rec.steps = rec.steps[keep_from..].to_vec();
                }
                if let Some(ref tail) = rec.output_tail {
                    if tail.len() > STATUS_OUTPUT_TAIL_BYTES {
                        rec.output_tail = Some(tail_utf8_bytes(tail, STATUS_OUTPUT_TAIL_BYTES));
                    }
                }
                if rec.elapsed_sec.is_none() {
                    if let Ok(created) = chrono::DateTime::parse_from_rfc3339(&rec.created_at) {
                        let end_ms = if matches!(
                            rec.status.as_str(),
                            "completed" | "failed" | "cancelled"
                        ) {
                            chrono::DateTime::parse_from_rfc3339(&rec.updated_at)
                                .map(|dt| dt.timestamp_millis())
                                .unwrap_or(now_ms)
                        } else {
                            now_ms
                        };
                        rec.elapsed_sec =
                            Some(((end_ms - created.timestamp_millis()).max(0) / 1000) as u64);
                    }
                }
            }
        }
        records
    }

    /// Paginated task listing backed by SQLite when `include_completed` is true and DB is attached,
    /// overlaid with live in-memory worker state so active tasks reflect real-time progress.
    pub async fn list_tasks_page(
        &self,
        include_completed: bool,
        limit: usize,
        offset: usize,
    ) -> TasksPage {
        let clamped_limit = limit.clamp(1, 100);
        let live_records = self.list_tasks_with_step_cap(include_completed, MAX_TASK_STEPS);

        if include_completed {
            if let Some(db) = self.db() {
                let live_ids: Vec<String> = live_records.iter().map(|r| r.task_id.clone()).collect();
                match db
                    .list_background_tasks_page_with_live_ids(live_ids, clamped_limit, offset)
                    .await
                {
                    Ok((unpersisted_ids, rows, db_total)) => {
                        let live_map: HashMap<String, BackgroundTaskRecord> = live_records
                            .into_iter()
                            .map(|r| (r.task_id.clone(), r))
                            .collect();
                        let total = db_total.saturating_add(unpersisted_ids.len());
                        let mut tasks: Vec<BackgroundTaskRecord> = unpersisted_ids
                            .into_iter()
                            .skip(offset)
                            .take(clamped_limit)
                            .filter_map(|id| live_map.get(&id).cloned())
                            .collect();
                        tasks.extend(rows.into_iter().map(|row| {
                            live_map
                                .get(&row.task_id)
                                .cloned()
                                .unwrap_or_else(|| background_task_record_from_row(row))
                        }));

                        let has_more = offset.saturating_add(tasks.len()) < total;
                        return TasksPage {
                            tasks,
                            total,
                            limit: clamped_limit,
                            offset,
                            has_more,
                        };
                    }
                    Err(err) => {
                        warn!("Failed to query paginated background tasks from SQLite, falling back to in-memory store: {err}");
                    }
                }
            }
        }

        let total = live_records.len();
        let tasks: Vec<BackgroundTaskRecord> = live_records
            .into_iter()
            .skip(offset)
            .take(clamped_limit)
            .collect();
        let has_more = offset.saturating_add(tasks.len()) < total;
        TasksPage {
            tasks,
            total,
            limit: clamped_limit,
            offset,
            has_more,
        }
    }

    pub async fn active_tasks_snapshot(&self) -> Vec<ActiveTaskSummary> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let g = self.inner.lock().await;
        let mut items: Vec<(bool, i64, ActiveTaskSummary)> = g
            .workers
            .values()
            .filter_map(|w| {
                let is_active = w.status == "running" || w.status == "waiting_approval";
                let is_recent = w
                    .finished_at_ms
                    .is_some_and(|fin| now_ms.saturating_sub(fin) <= ACTIVE_TASKS_RECENT_WINDOW_MS);
                if !is_active && !is_recent {
                    return None;
                }
                let sort_ts = w.finished_at_ms.unwrap_or(w.created_at_ms);
                Some((
                    is_active,
                    sort_ts,
                    ActiveTaskSummary {
                        task_id: w.task_id.clone(),
                        title: w.title.clone(),
                        status: w.status.clone(),
                        current_step: w
                            .current_step
                            .clone()
                            .or_else(|| (!w.progress.is_empty()).then(|| w.progress.clone())),
                        elapsed_sec: w.elapsed_sec(now_ms),
                        summary: if w.is_terminal() {
                            let raw = w.summary.trim();
                            if !raw.is_empty() {
                                Some(raw.to_string())
                            } else {
                                w.error
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(ToString::to_string)
                            }
                        } else {
                            None
                        },
                    },
                ))
            })
            .collect();
        items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        items.into_iter().take(6).map(|(_, _, s)| s).collect()
    }

    pub async fn format_active_tasks_context(&self) -> Option<String> {
        fn sanitize_field(raw: &str, max_bytes: usize) -> String {
            let one_line: String = raw
                .chars()
                .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
                .collect();
            let safe = one_line
                .replace("[/ACTIVE_TASKS]", "(/ACTIVE_TASKS)")
                .replace("[ACTIVE_TASKS]", "(ACTIVE_TASKS)")
                .replace("[/ACTIVE_WORK]", "(/ACTIVE_WORK)")
                .replace("[ACTIVE_WORK]", "(ACTIVE_WORK)");
            truncate_utf8_bytes(safe.trim(), max_bytes)
        }

        let tasks = self.active_tasks_snapshot().await;
        if tasks.is_empty() {
            return None;
        }
        let mut lines = Vec::with_capacity(tasks.len() + 2);
        lines.push("[ACTIVE_TASKS]".to_string());
        for t in tasks {
            let title = sanitize_field(&t.title, 120);
            let title = if title.is_empty() {
                "-".to_string()
            } else {
                title
            };
            let step = t
                .current_step
                .as_deref()
                .map(|s| sanitize_field(s, 80))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "-".to_string());
            let summary_part = t
                .summary
                .as_deref()
                .map(|s| sanitize_field(s, 480))
                .filter(|s| !s.is_empty())
                .map(|s| format!(" | summary={s}"))
                .unwrap_or_default();
            lines.push(format!(
                "- {} | {} | status={} | step={} | elapsed={}s{}",
                t.task_id, title, t.status, step, t.elapsed_sec, summary_part
            ));
        }
        lines.push("[/ACTIVE_TASKS]".to_string());
        Some(lines.join("\n"))
    }

    pub async fn get_status(&self, task_id: &str) -> Value {
        let g = self.inner.lock().await;
        let Some(w) = g.workers.get(task_id) else {
            return json!({ "ok": false, "error": "task_not_found", "task_id": task_id });
        };
        let now_ms = chrono::Utc::now().timestamp_millis();
        let summary = if w.summary.is_empty() {
            let joined = w.output_chunks.concat();
            let trimmed = joined.trim();
            let chars: Vec<char> = trimmed.chars().collect();
            if chars.len() > 300 {
                chars[chars.len() - 300..].iter().collect()
            } else {
                trimmed.to_string()
            }
        } else {
            w.summary.clone()
        };
        let steps: Vec<ThinkingStep> = w
            .steps
            .iter()
            .rev()
            .take(STATUS_MAX_STEPS)
            .rev()
            .cloned()
            .collect();
        let output_tail = (!w.output_tail.is_empty())
            .then(|| tail_utf8_bytes(&w.output_tail, STATUS_OUTPUT_TAIL_BYTES));
        json!({
            "ok": true,
            "task_id": w.task_id,
            "title": w.title,
            "status": w.status,
            "progress": w.progress,
            "current_step": w.current_step,
            "steps": steps,
            "output_tail": output_tail,
            "elapsed_sec": w.elapsed_sec(now_ms),
            "summary": summary,
            "error": w.error,
            "created_at": w.created_at,
            "updated_at": w.updated_at,
        })
    }

    pub async fn steer(&self, task_id: &str, instruction: &str) -> Value {
        let session_id = {
            let g = self.inner.lock().await;
            let Some(w) = g.workers.get(task_id) else {
                return json!({ "ok": false, "error": "task_not_found", "task_id": task_id });
            };
            if w.status != "running" && w.status != "waiting_approval" {
                return json!({
                    "ok": false,
                    "error": format!("Task is in terminal state '{}'", w.status),
                    "task_id": task_id,
                });
            }
            let Some(sid) = w.session_id.clone() else {
                return json!({
                    "ok": false,
                    "error": "Task session is still initializing",
                    "task_id": task_id,
                });
            };
            sid
        };

        if let Err(err) = self.opencode.steer_session(&session_id, instruction).await {
            return json!({ "ok": false, "error": err.to_string(), "task_id": task_id });
        }

        let mut g = self.inner.lock().await;
        let status = if let Some(w) = g.workers.get_mut(task_id) {
            w.progress = "Получено уточнение".to_string();
            self.sync_store(w);
            w.status.clone()
        } else {
            "running".to_string()
        };
        json!({ "ok": true, "task_id": task_id, "status": status })
    }

    pub async fn cancel(&self, task_id: &str) -> Value {
        self.cancel_inner(task_id, true).await
    }

    pub async fn cancel_silent(&self, task_id: &str) -> Value {
        self.cancel_inner(task_id, false).await
    }

    async fn cancel_inner(&self, task_id: &str, emit_notify: bool) -> Value {
        let (session_id, payload) = {
            let mut g = self.inner.lock().await;
            let Some(w) = g.workers.get_mut(task_id) else {
                return json!({ "ok": false, "error": "task_not_found", "task_id": task_id });
            };
            if w.status == "completed" || w.status == "failed" || w.status == "cancelled" {
                return json!({
                    "ok": true,
                    "task_id": task_id,
                    "status": w.status,
                    "already_stopped": true,
                });
            }
            let finished_ms = chrono::Utc::now().timestamp_millis();
            w.status = "cancelled".to_string();
            w.finished_at_ms = Some(finished_ms);
            w.progress = "Отменено".to_string();
            w.current_step = Some("Отменено".to_string());
            w.approval_id = None;
            w.summary = "Задача отменена пользователем.".to_string();
            self.sync_store(w);
            let sid = w.session_id.clone();
            let is_primary = w.is_primary;
            let payload = TaskCompletionPayload {
                task_id: w.task_id.clone(),
                title: w.title.clone(),
                status: "cancelled".to_string(),
                summary: w.summary.clone(),
                audio_target: w.audio_target,
                is_media_playback: w.is_media_playback,
                ask_user: false,
                approval_id: None,
                approval_action: None,
                steps: w.steps.clone(),
                reasoning_summary: w.clean_reasoning_summary(),
                duration_ms: Some(w.duration_ms(finished_ms)),
            };
            if let Some(h) = g.spawn_tasks.remove(task_id) {
                h.abort();
            }
            g.release_task_slot(task_id);
            if let Some(ref s) = sid {
                if g.session_to_task.get(s).map(String::as_str) == Some(task_id) {
                    g.session_to_task.remove(s);
                }
                if is_primary
                    && g.primary_worker
                        .as_ref()
                        .is_some_and(|pw| pw.session_id == *s)
                {
                    g.primary_worker = None;
                }
            }
            let active_now = g.active_worker_count();
            self.update_active_count(active_now);
            info!(
                target: "engram_core::opencode",
                task_id = %task_id,
                active_workers = active_now,
                "Background worker cancelled"
            );
            (sid, payload)
        };

        if let Some(sid) = session_id {
            if self.opencode.is_connected() {
                if let Err(err) = self.opencode.interrupt_session(&sid).await {
                    warn!("Failed to interrupt worker session {sid}: {err}");
                }
            }
            self.spawn_delete_worker_session(sid);
        }

        self.emit_task_transcript(
            task_id,
            &payload.title,
            "cancelled",
            Some(&payload.summary),
            payload.reasoning_summary.as_deref(),
            false,
        );
        if emit_notify {
            self.emit_completion(payload).await;
        }
        json!({ "ok": true, "task_id": task_id, "status": "cancelled" })
    }

    pub async fn mark_waiting_approval(
        &self,
        session_id: &str,
        action: &str,
        approval_id: Option<&str>,
    ) -> bool {
        let payload = {
            let mut g = self.inner.lock().await;
            let Some(task_id) = g.session_to_task.get(session_id).cloned() else {
                return false;
            };
            let Some(w) = g.workers.get_mut(&task_id) else {
                return false;
            };
            if w.status != "running" {
                return false;
            }
            w.status = "waiting_approval".to_string();
            w.progress = format!("Ждёт подтверждения: {action}");
            w.current_step = Some(format!("Ожидает подтверждения: {action}"));
            w.approval_id = approval_id.map(str::to_string);
            w.steps.push(ThinkingStep {
                id: approval_id
                    .map(|id| format!("appr-{id}"))
                    .unwrap_or_else(|| format!("appr-{}", w.steps.len() + 1)),
                kind: ThinkingStepKind::Approval,
                label: "Ожидает подтверждения".to_string(),
                detail: Some(action.to_string()),
                args_json: None,
                result_preview: None,
                command: None,
                exit_code: None,
                error: None,
                status: ThinkingStepStatus::Running,
                started_at: unix_ms_now(),
                finished_at: None,
                duration_ms: None,
            });
            self.sync_store(w);
            let now_ms = chrono::Utc::now().timestamp_millis();
            TaskCompletionPayload {
                task_id: w.task_id.clone(),
                title: w.title.clone(),
                status: "waiting_approval".to_string(),
                summary: format!("Нужно подтверждение: {action}"),
                audio_target: w.audio_target,
                is_media_playback: w.is_media_playback,
                ask_user: false,
                approval_id: approval_id.map(str::to_string),
                approval_action: Some(action.to_string()),
                steps: w.steps.clone(),
                reasoning_summary: w.clean_reasoning_summary(),
                duration_ms: Some(w.duration_ms(now_ms)),
            }
        };
        self.emit_task_transcript(
            &payload.task_id,
            &payload.title,
            "waiting_approval",
            Some(&payload.summary),
            None,
            false,
        );
        self.emit_completion(payload).await;
        true
    }

    pub async fn mark_approval_resolved(&self, session_id: &str, approved: bool) {
        let mut g = self.inner.lock().await;
        let Some(task_id) = g.session_to_task.get(session_id).cloned() else {
            return;
        };
        let Some(w) = g.workers.get_mut(&task_id) else {
            return;
        };
        if w.status != "waiting_approval" {
            return;
        }
        w.status = "running".to_string();
        w.approval_id = None;
        w.progress = if approved {
            "Подтверждено, продолжаю".to_string()
        } else {
            "Действие отклонено".to_string()
        };
        w.current_step = Some(w.progress.clone());
        let now = unix_ms_now();
        if let Some(step) = w
            .steps
            .iter_mut()
            .rev()
            .find(|s| s.kind == ThinkingStepKind::Approval && s.status == ThinkingStepStatus::Running)
        {
            step.status = if approved {
                ThinkingStepStatus::Completed
            } else {
                ThinkingStepStatus::Failed
            };
            step.finished_at = Some(now);
            step.duration_ms = Some(now.saturating_sub(step.started_at));
        }
        self.sync_store(w);
    }

    async fn on_item_started(&self, session_id: &str, item: &Value) {
        let Some(info) = describe_started_item(item) else {
            return;
        };
        let mut g = self.inner.lock().await;
        let Some(task_id) = g.session_to_task.get(session_id).cloned() else {
            return;
        };
        let Some(w) = g.workers.get_mut(&task_id) else {
            return;
        };
        if w.status == "cancelled" {
            return;
        }
        if is_media_playback_tool(&info.label) {
            w.is_media_playback = true;
        }
        if is_browser_audio_tool(&info.label) {
            w.used_browser_audio_tool = true;
        }
        if matches!(info.kind, ThinkingStepKind::Tool | ThinkingStepKind::Command)
            && !w.output_chunks.is_empty()
        {
            w.move_pending_output_to_reasoning();
        }
        if info.kind == ThinkingStepKind::Reasoning {
            w.separate_reasoning_block();
            w.reasoning_step_has_delta = false;
        }
        w.current_step = Some(match info.kind {
            ThinkingStepKind::Reasoning => "Обдумывает...".to_string(),
            ThinkingStepKind::Tool => format!("MCP: {}", info.label),
            ThinkingStepKind::Command => {
                if info.label.starts_with("agent-browser") {
                    crate::memory::redact_secrets(&info.label)
                } else {
                    format!(
                        "Команда: {}",
                        crate::memory::redact_secrets(
                            info.detail.as_deref().unwrap_or(&info.label)
                        )
                    )
                }
            }
            ThinkingStepKind::Approval => "Ожидает подтверждения".to_string(),
        });
        let step_id = if info.item_id.is_empty() {
            format!("step-{}", w.steps.len() + 1)
        } else {
            info.item_id
        };
        if !w.steps.iter().any(|s| s.id == step_id) {
            let mut step = ThinkingStep {
                id: step_id,
                kind: info.kind,
                label: info.label,
                detail: info.detail,
                args_json: None,
                result_preview: None,
                command: info.command,
                exit_code: None,
                error: None,
                status: ThinkingStepStatus::Running,
                started_at: unix_ms_now(),
                finished_at: None,
                duration_ms: None,
            };
            step.sanitize_bounds();
            w.steps.push(step);
        }
        self.sync_store(w);
    }

    async fn on_reasoning_delta(&self, session_id: &str, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let mut g = self.inner.lock().await;
        let Some(task_id) = g.session_to_task.get(session_id).cloned() else {
            return;
        };
        let Some(w) = g.workers.get_mut(&task_id) else {
            return;
        };
        if w.status == "cancelled" {
            return;
        }
        w.append_reasoning(delta);
        w.reasoning_step_has_delta = true;
        if w.current_step.is_none() {
            w.current_step = Some("Обдумывает...".to_string());
        }
        self.sync_store_throttled(w);
    }

    async fn on_reasoning_completed(&self, session_id: &str, summary: &str) {
        let mut g = self.inner.lock().await;
        let Some(task_id) = g.session_to_task.get(session_id).cloned() else {
            return;
        };
        let Some(w) = g.workers.get_mut(&task_id) else {
            return;
        };
        if w.status == "cancelled" {
            return;
        }
        let now = unix_ms_now();
        if let Some(step) = w
            .steps
            .iter_mut()
            .rev()
            .find(|s| s.kind == ThinkingStepKind::Reasoning && s.status == ThinkingStepStatus::Running)
        {
            step.status = ThinkingStepStatus::Completed;
            step.finished_at = Some(now);
            step.duration_ms = Some(now.saturating_sub(step.started_at));
        }
        if !w.reasoning_step_has_delta && !summary.trim().is_empty() {
            w.separate_reasoning_block();
            w.append_reasoning(summary.trim());
        }
        w.reasoning_step_has_delta = false;
        self.sync_store(w);
    }

    async fn on_tool_completed(&self, session_id: &str, name: &str, summary: &str) {
        let mut g = self.inner.lock().await;
        let Some(task_id) = g.session_to_task.get(session_id).cloned() else {
            return;
        };
        let Some(w) = g.workers.get_mut(&task_id) else {
            return;
        };
        if w.status == "cancelled" {
            return;
        }
        if is_media_playback_tool(name) {
            w.is_media_playback = true;
        }
        if is_browser_audio_tool(name) {
            w.used_browser_audio_tool = true;
        }
        let is_failed = summary.starts_with("failed");
        complete_thinking_step(&mut w.steps, name, summary, is_failed);
        self.sync_store(w);
    }

    async fn on_tool_call_event(&self, session_id: &str, ev: ToolCallEvent) {
        let mut g = self.inner.lock().await;
        let Some(task_id) = g.session_to_task.get(session_id).cloned() else {
            return;
        };
        let Some(w) = g.workers.get_mut(&task_id) else {
            return;
        };
        if w.status == "cancelled" {
            return;
        }
        if is_media_playback_tool(&ev.name) {
            w.is_media_playback = true;
        }
        let is_browser_audio = is_browser_audio_tool(&ev.name);
        if is_browser_audio {
            w.used_browser_audio_tool = true;
        }
        let is_finished = ev.finished_at_ms.is_some() || ev.status != "running";
        let step_kind = if ev.kind == "command" {
            ThinkingStepKind::Command
        } else {
            ThinkingStepKind::Tool
        };
        let had_prior_step = w.steps.iter().any(|s| s.id == ev.call_id);
        if (!is_finished || !had_prior_step) && !w.output_chunks.is_empty() {
            w.move_pending_output_to_reasoning();
        }
        if !is_finished {
            info!(
                target: "engram_core::opencode",
                task_id = %task_id,
                call_id = %ev.call_id,
                tool = %ev.name,
                "Worker tool started"
            );
            if let Some(step) = w.steps.iter_mut().rev().find(|s| s.id == ev.call_id) {
                if step.label.eq_ignore_ascii_case("execute")
                    || step.label.eq_ignore_ascii_case("codemode_execute")
                    || step.label.eq_ignore_ascii_case("mcp_tool")
                {
                    step.label = ev.name.clone();
                    step.kind = step_kind.clone();
                    w.current_step = Some(if step_kind == ThinkingStepKind::Command {
                        if ev.name.starts_with("agent-browser") {
                            crate::memory::redact_secrets(&ev.name)
                        } else {
                            let preview = ev
                                .command
                                .as_deref()
                                .map(|c| {
                                    let redacted = crate::memory::redact_secrets(c.trim());
                                    truncate_utf8_bytes(&redacted, 100)
                                })
                                .unwrap_or_else(|| ev.name.clone());
                            format!("Команда: {preview}")
                        }
                    } else {
                        format!("MCP: {}", ev.name)
                    });
                }
                if ev.args_json.is_some() {
                    step.args_json = ev.args_json.clone();
                }
                if let Some(ref cmd) = ev.command {
                    step.command = Some(cmd.clone());
                    if step.detail.is_none() {
                        step.detail = Some(truncate_utf8_bytes(cmd.trim(), 160));
                    }
                    if step.kind == ThinkingStepKind::Command
                        && w.current_step.as_deref().is_some_and(|s| {
                            s == "Команда: shell" || s == "Команда: bash"
                        })
                    {
                        let redacted = crate::memory::redact_secrets(cmd.trim());
                        w.current_step =
                            Some(format!("Команда: {}", truncate_utf8_bytes(&redacted, 100)));
                    }
                }
                step.sanitize_bounds();
            } else {
                let detail = ev
                    .command
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        ev.args_json
                            .as_deref()
                            .filter(|s| !s.trim().is_empty() && s.trim() != "{}")
                    })
                    .map(|s| truncate_utf8_bytes(s.trim(), 160));
                let mut step = ThinkingStep {
                    id: if ev.call_id.is_empty() {
                        format!("tool-{}", w.steps.len() + 1)
                    } else {
                        ev.call_id.clone()
                    },
                    kind: step_kind,
                    label: ev.name.clone(),
                    detail,
                    args_json: ev.args_json.clone(),
                    result_preview: None,
                    command: ev.command.clone(),
                    exit_code: None,
                    error: None,
                    status: ThinkingStepStatus::Running,
                    started_at: ev.started_at_ms.max(0) as u64,
                    finished_at: None,
                    duration_ms: None,
                };
                step.sanitize_bounds();
                w.steps.push(step);
            }
        } else {
            if is_browser_audio {
                let parsed_active = ev
                    .result_preview
                    .as_deref()
                    .and_then(extract_browser_audio_active_from_result)
                    .or_else(|| (ev.status == "failed").then_some(false));
                if let Some(active) = parsed_active {
                    self.state.update_media(|m| {
                        m.browser_audio_active = Some(active);
                    });
                }
            }
            info!(
                target: "engram_core::opencode",
                task_id = %task_id,
                call_id = %ev.call_id,
                tool = %ev.name,
                status = %ev.status,
                duration_ms = ev.duration_ms.unwrap_or(0),
                "Worker tool finished"
            );
            let next_status = if ev.status == "failed" {
                ThinkingStepStatus::Failed
            } else {
                ThinkingStepStatus::Completed
            };
            let idx = (!ev.call_id.is_empty())
                .then(|| w.steps.iter().rposition(|s| s.id == ev.call_id))
                .flatten()
                .or_else(|| {
                    w.steps.iter().rposition(|s| {
                        matches!(s.kind, ThinkingStepKind::Tool | ThinkingStepKind::Command)
                            && s.label == ev.name
                    })
                });
            if let Some(i) = idx {
                let step = &mut w.steps[i];
                if step.label.eq_ignore_ascii_case("execute")
                    || step.label.eq_ignore_ascii_case("codemode_execute")
                    || step.label.eq_ignore_ascii_case("mcp_tool")
                {
                    step.label = ev.name.clone();
                    step.kind = step_kind;
                }
                if ev.args_json.is_some() {
                    step.args_json = ev.args_json.clone();
                }
                if ev.result_preview.is_some() {
                    step.result_preview = ev.result_preview.clone();
                }
                if ev.command.is_some() {
                    step.command = ev.command.clone();
                }
                if ev.exit_code.is_some() {
                    step.exit_code = ev.exit_code;
                }
                if ev.error.is_some() {
                    step.error = ev.error.clone();
                }
                if step.status == ThinkingStepStatus::Running {
                    step.status = next_status;
                    step.finished_at = ev.finished_at_ms.map(|v| v.max(0) as u64);
                    step.duration_ms = ev.duration_ms.map(|v| v.max(0) as u64);
                }
                step.sanitize_bounds();
            } else {
                let detail = ev
                    .command
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        ev.args_json
                            .as_deref()
                            .filter(|s| !s.trim().is_empty() && s.trim() != "{}")
                    })
                    .or(ev.result_preview.as_deref())
                    .map(|s| truncate_utf8_bytes(s.trim(), 160));
                let mut step = ThinkingStep {
                    id: if ev.call_id.is_empty() {
                        format!("tool-{}", w.steps.len() + 1)
                    } else {
                        ev.call_id.clone()
                    },
                    kind: step_kind,
                    label: ev.name.clone(),
                    detail,
                    args_json: ev.args_json,
                    result_preview: ev.result_preview,
                    command: ev.command,
                    exit_code: ev.exit_code,
                    error: ev.error,
                    status: next_status,
                    started_at: ev.started_at_ms.max(0) as u64,
                    finished_at: ev.finished_at_ms.map(|v| v.max(0) as u64),
                    duration_ms: ev.duration_ms.map(|v| v.max(0) as u64),
                };
                step.sanitize_bounds();
                w.steps.push(step);
            }
        }
        self.sync_store(w);
    }

    async fn on_command_output_delta(&self, session_id: &str, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let mut g = self.inner.lock().await;
        let Some(task_id) = g.session_to_task.get(session_id).cloned() else {
            return;
        };
        let Some(w) = g.workers.get_mut(&task_id) else {
            return;
        };
        if w.status == "cancelled" {
            return;
        }
        w.output_tail.push_str(delta);
        self.sync_store_throttled(w);
    }

    async fn on_delta(&self, session_id: &str, msg_id: Option<&str>, delta: &str) {
        let mut g = self.inner.lock().await;
        let Some(task_id) = g.session_to_task.get(session_id).cloned() else {
            return;
        };
        let Some(w) = g.workers.get_mut(&task_id) else {
            return;
        };
        if w.status == "cancelled" {
            return;
        }
        if let Some(id) = msg_id.map(str::trim).filter(|s| !s.is_empty()) {
            if w.current_output_msg_id.as_deref() != Some(id) && !w.output_chunks.is_empty() {
                w.move_pending_output_to_reasoning();
            }
            w.current_output_msg_id = Some(id.to_string());
        }
        w.output_chunks.push(delta.to_string());
        w.output_tail.push_str(delta);
        w.progress = "Генерация результата".to_string();
        w.current_step = Some("Генерация результата".to_string());
        self.sync_store_throttled(w);
    }

    async fn on_tool_progress(&self, session_id: &str, label: &str) {
        let mut g = self.inner.lock().await;
        let Some(task_id) = g.session_to_task.get(session_id).cloned() else {
            return;
        };
        let Some(w) = g.workers.get_mut(&task_id) else {
            return;
        };
        if w.status == "cancelled" {
            return;
        }
        w.progress = label.to_string();
        w.current_step = Some(label.to_string());
        self.sync_store(w);
    }

    async fn on_turn_completed(&self, session_id: &str, params: &Value) {
        let (payload, ephemeral_sid_to_delete, used_browser_audio_tool) = {
            let mut g = self.inner.lock().await;
            let Some(task_id) = g.session_to_task.get(session_id).cloned() else {
                return;
            };
            let Some(w) = g.workers.get_mut(&task_id) else {
                return;
            };
            if w.status == "cancelled" {
                return;
            }
            w.approval_id = None;
            let now = unix_ms_now();
            for step in &mut w.steps {
                if step.status == ThinkingStepStatus::Running {
                    step.status = ThinkingStepStatus::Completed;
                    step.finished_at = Some(now);
                    step.duration_ms = Some(now.saturating_sub(step.started_at));
                }
            }
            let err_val = params.get("error").filter(|v| !v.is_null());
            let finished_ms = chrono::Utc::now().timestamp_millis();
            w.finished_at_ms = Some(finished_ms);
            let mut ask_user = false;
            if let Some(err) = err_val {
                let err_str = err
                    .as_str()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| err.to_string());
                w.status = "failed".to_string();
                w.error = Some(err_str.clone());
                w.progress = "Ошибка выполнения".to_string();
                w.current_step = Some("Ошибка выполнения".to_string());
                w.summary = format!("Ошибка: {err_str}");
            } else {
                w.status = "completed".to_string();
                let full_text = w.output_chunks.concat();
                let trimmed = full_text.trim();
                if let Some(question) = extract_ask_user_question(trimmed) {
                    ask_user = true;
                    w.progress = "Ждёт ответа пользователя".to_string();
                    w.current_step = None;
                    w.summary = question;
                } else {
                    w.progress = "Готово".to_string();
                    w.current_step = None;
                    w.summary = if trimmed.is_empty() {
                        DEFAULT_COMPLETED_SUMMARY.to_string()
                    } else {
                        trimmed.chars().take(RESULT_SUMMARY_MAX_CHARS).collect()
                    };
                }
            }
            self.sync_store(w);
            let is_primary = w.is_primary;
            let used_browser_audio_tool = w.used_browser_audio_tool;
            let succeeded = w.status == "completed";
            let payload = TaskCompletionPayload {
                task_id: w.task_id.clone(),
                title: w.title.clone(),
                status: w.status.clone(),
                summary: w.summary.clone(),
                audio_target: w.audio_target,
                is_media_playback: w.is_media_playback,
                ask_user,
                approval_id: None,
                approval_action: None,
                steps: w.steps.clone(),
                reasoning_summary: w.clean_reasoning_summary(),
                duration_ms: Some(w.duration_ms(finished_ms)),
            };

            if g.session_to_task.get(session_id).map(String::as_str) == Some(task_id.as_str()) {
                g.session_to_task.remove(session_id);
            }
            g.release_task_slot(&task_id);
            let mut delete_sid = None;
            if is_primary {
                let still_current_primary = g
                    .primary_worker
                    .as_ref()
                    .is_some_and(|pw| pw.session_id == session_id);
                if succeeded && still_current_primary {
                    if let Some(pw) = g.primary_worker.as_mut() {
                        pw.last_active_at = Instant::now();
                    }
                } else {
                    if still_current_primary {
                        g.primary_worker = None;
                    }
                    // Either failed or detached by `reset_primary_worker()` while in flight.
                    delete_sid = Some(session_id.to_string());
                }
            } else {
                delete_sid = Some(session_id.to_string());
            }
            let active_now = g.active_worker_count();
            self.update_active_count(active_now);
            info!(
                target: "engram_core::opencode",
                task_id = %payload.task_id,
                status = %payload.status,
                duration_ms = payload.duration_ms.unwrap_or(0.0) as u64,
                ask_user = payload.ask_user,
                active_workers = active_now,
                "Background worker finished"
            );
            (payload, delete_sid, used_browser_audio_tool)
        };

        if let Some(sid) = ephemeral_sid_to_delete {
            self.spawn_delete_worker_session(sid);
        }

        let consolidate_eligible = is_consolidate_eligible_task_event(
            &payload.status,
            payload.is_media_playback,
            Some(&payload.summary),
        );
        self.emit_task_transcript(
            &payload.task_id,
            &payload.title,
            &payload.status,
            Some(&payload.summary),
            payload.reasoning_summary.as_deref(),
            consolidate_eligible,
        );
        let browser_audio_silent =
            used_browser_audio_tool && self.state.browser_audio_active() == Some(false);
        if payload.status == "completed"
            && !payload.ask_user
            && payload.is_media_playback
            && !browser_audio_silent
            && self.state.is_station_media_audible()
        {
            info!(
                task_id = %payload.task_id,
                title = %payload.title,
                "Suppressing spoken completion notification for media worker because Station 2 media playback is active"
            );
            self.emit_silent_completion(payload).await;
            return;
        }
        if browser_audio_silent {
            warn!(
                task_id = %payload.task_id,
                title = %payload.title,
                "Browser audio worker finished with browser_audio_active=false; routing to VoiceFront narration instead of silent completion"
            );
        }
        self.emit_completion(payload).await;
    }

    async fn on_opencode_disconnected(&self, reason: &str) {
        let failed_notifications: Vec<TaskCompletionPayload> = {
            let mut g = self.inner.lock().await;
            for (_, h) in g.spawn_tasks.drain() {
                h.abort();
            }
            g.primary_worker = None;
            g.primary_reserved_task_id = None;
            g.overflow_reserved_task_id = None;
            g.session_to_task.clear();
            let mut out = Vec::new();
            for w in g.workers.values_mut() {
                if w.status == "running" || w.status == "waiting_approval" {
                    let finished_ms = chrono::Utc::now().timestamp_millis();
                    w.status = "failed".to_string();
                    w.finished_at_ms = Some(finished_ms);
                    w.approval_id = None;
                    w.error = Some(reason.to_string());
                    w.progress = "Соединение с OpenCode потеряно".to_string();
                    w.current_step = Some("Соединение с OpenCode потеряно".to_string());
                    w.summary = format!("Ошибка: {reason}");
                    self.sync_store(w);
                    out.push(TaskCompletionPayload {
                        task_id: w.task_id.clone(),
                        title: w.title.clone(),
                        status: "failed".to_string(),
                        summary: w.summary.clone(),
                        audio_target: w.audio_target,
                        is_media_playback: w.is_media_playback,
                        ask_user: false,
                        approval_id: None,
                        approval_action: None,
                        steps: w.steps.clone(),
                        reasoning_summary: w.clean_reasoning_summary(),
                        duration_ms: Some(w.duration_ms(finished_ms)),
                    });
                }
            }
            self.update_active_count(0);
            for p in &out {
                info!(
                    target: "engram_core::opencode",
                    task_id = %p.task_id,
                    reason = %reason,
                    "Background worker failed on OpenCode disconnect"
                );
            }
            out
        };
        for payload in failed_notifications {
            self.emit_task_transcript(
                &payload.task_id,
                &payload.title,
                "failed",
                Some(&payload.summary),
                payload.reasoning_summary.as_deref(),
                false,
            );
            self.emit_completion(payload).await;
        }
    }

    pub async fn stop_all(&self) {
        let mut g = self.inner.lock().await;
        for (_, h) in g.spawn_tasks.drain() {
            h.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::OpenCodeConfig;

    #[tokio::test]
    async fn test_task_manager_live_fields_and_cancel() {
        let store = StateStore::new(false);
        let opencode = OpenCodeClient::new(OpenCodeConfig::default(), Some(store.clone()), None);
        let mgr = BackgroundTaskManager::new(opencode, store.clone(), None).await;

        let spawned = mgr.spawn("Тестовая задача", "Сделай дело", None).await;
        assert_eq!(spawned["ok"], true);
        let task_id = spawned["task_id"].as_str().unwrap().to_string();

        {
            let mut g = mgr.inner.lock().await;
            g.session_to_task
                .insert("ses-bg-1".to_string(), task_id.clone());
            if let Some(w) = g.workers.get_mut(&task_id) {
                w.session_id = Some("ses-bg-1".to_string());
            }
        }

        mgr.on_item_started(
            "ses-bg-1",
            &json!({ "id": "item-1", "type": "mcpToolCall", "server": "obsidian", "tool": "search" }),
        )
        .await;
        mgr.on_reasoning_delta("ses-bg-1", "Анализирую заметки...").await;
        mgr.on_command_output_delta("ses-bg-1", "output line 1\n").await;
        mgr.on_tool_completed("ses-bg-1", "obsidian/search", "completed (3 hits)")
            .await;

        let rec = store.get_task(&task_id).expect("task in store");
        assert_eq!(rec.current_step.as_deref(), Some("MCP: obsidian/search"));
        assert_eq!(rec.reasoning_preview.as_deref(), Some("Анализирую заметки..."));
        assert_eq!(rec.output_tail.as_deref(), Some("output line 1\n"));
        assert_eq!(rec.steps.len(), 1);
        assert_eq!(rec.steps[0].status, ThinkingStepStatus::Completed);

        assert!(
            mgr.mark_waiting_approval("ses-bg-1", "rm -rf /tmp/x", Some("appr-123"))
                .await
        );
        let waiting = store.get_task(&task_id).unwrap();
        assert_eq!(waiting.status, "waiting_approval");
        assert_eq!(waiting.approval_id.as_deref(), Some("appr-123"));

        let cancelled = mgr.cancel(&task_id).await;
        assert_eq!(cancelled["ok"], true);
        assert_eq!(cancelled["status"], "cancelled");
        let after = store.get_task(&task_id).unwrap();
        assert_eq!(after.status, "cancelled");
        assert!(after.approval_id.is_none());

        let snap = store.snapshot(None, None, false);
        let transcript = snap["dialogue"]["transcript"].as_array().unwrap();
        assert!(transcript
            .iter()
            .any(|e| e["kind"] == "task_event" && e["task_ref"]["status"] == "cancelled"));
    }

    #[tokio::test]
    async fn test_task_manager_persists_snapshots_to_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ConversationDb::open(dir.path().join("engram.db")).unwrap());
        let store = StateStore::new(false);
        let opencode = OpenCodeClient::new(OpenCodeConfig::default(), Some(store.clone()), None);
        let mgr = BackgroundTaskManager::new(opencode, store.clone(), None).await;
        mgr.set_db(Arc::clone(&db));

        let spawned = mgr.spawn("Индексация", "Сделай отчёт", None).await;
        let task_id = spawned["task_id"].as_str().unwrap().to_string();
        {
            let mut g = mgr.inner.lock().await;
            if let Some(h) = g.spawn_tasks.remove(&task_id) {
                h.abort();
            }
            g.session_to_task
                .insert("ses-db-1".to_string(), task_id.clone());
            if let Some(w) = g.workers.get_mut(&task_id) {
                w.status = "running".to_string();
                w.error = None;
                w.session_id = Some("ses-db-1".to_string());
            }
        }
        mgr.on_tool_progress("ses-db-1", "Читаю файлы").await;
        mgr.on_delta("ses-db-1", None, "Отчёт готов.").await;
        mgr.on_turn_completed("ses-db-1", &json!({})).await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let rows = db.list_background_tasks(10).await.unwrap();
            if rows
                .iter()
                .any(|r| r.task_id == task_id && r.status == "completed")
            {
                let row = rows.into_iter().find(|r| r.task_id == task_id).unwrap();
                assert_eq!(row.title.as_deref(), Some("Индексация"));
                assert_eq!(row.summary.as_deref(), Some("Отчёт готов."));
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for background_tasks SQLite upsert"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    #[tokio::test]
    async fn test_task_manager_status_enrichment_active_context_and_silent_media_completion() {
        let store = StateStore::new(false);
        let opencode = OpenCodeClient::new(OpenCodeConfig::default(), Some(store.clone()), None);
        let notified: Arc<std::sync::Mutex<Vec<(String, String)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let notified_cb = Arc::clone(&notified);
        let mgr = BackgroundTaskManager::new(
            opencode,
            store.clone(),
            Some(Arc::new(move |tid, _title, status, _summary| {
                notified_cb
                    .lock()
                    .unwrap()
                    .push((tid.to_string(), status.to_string()));
            })),
        )
        .await;

        // 1. Media playback worker completes while Station 2 media is audible -> notification suppressed
        let media_spawn = mgr
            .spawn(
                "Включить YouTube Music",
                "Открой YouTube Music через agent-browser и вызови media_play_browser_audio(action=\"start\")",
                None,
            )
            .await;
        let media_tid = media_spawn["task_id"].as_str().unwrap().to_string();
        {
            let mut g = mgr.inner.lock().await;
            if let Some(h) = g.spawn_tasks.remove(&media_tid) {
                h.abort();
            }
            g.session_to_task
                .insert("ses-media-1".to_string(), media_tid.clone());
            if let Some(w) = g.workers.get_mut(&media_tid) {
                w.status = "running".to_string();
                w.session_id = Some("ses-media-1".to_string());
            }
        }
        mgr.on_item_started(
            "ses-media-1",
            &json!({ "id": "m1", "type": "mcpToolCall", "server": "engram-media", "tool": "media_play_browser_audio" }),
        )
        .await;
        mgr.on_command_output_delta("ses-media-1", "playing stream\n").await;

        let st = mgr.get_status(&media_tid).await;
        assert_eq!(st["ok"], true);
        assert_eq!(st["current_step"], "MCP: engram-media/media_play_browser_audio");
        assert_eq!(st["steps"].as_array().unwrap().len(), 1);
        assert_eq!(st["output_tail"], "playing stream\n");
        assert!(st["elapsed_sec"].as_u64().is_some());

        let ctx = mgr
            .format_active_tasks_context()
            .await
            .expect("active tasks header");
        assert!(ctx.contains("[ACTIVE_TASKS]"));
        assert!(ctx.contains(&media_tid));
        assert!(ctx.contains("status=running"));

        store.update_media(|m| {
            m.browser_streaming = true;
            m.playback_state = "playing".to_string();
        });
        mgr.on_turn_completed("ses-media-1", &json!({})).await;
        assert!(
            notified.lock().unwrap().is_empty(),
            "successful media worker must suppress TTS notification when playback is active"
        );

        // 2. Non-media worker completing while unrelated music is playing MUST still notify
        let research_spawn = mgr
            .spawn("Анализ отчёта", "Проверь заметки по проекту", None)
            .await;
        let research_tid = research_spawn["task_id"].as_str().unwrap().to_string();
        {
            let mut g = mgr.inner.lock().await;
            if let Some(h) = g.spawn_tasks.remove(&research_tid) {
                h.abort();
            }
            g.session_to_task
                .insert("ses-research-1".to_string(), research_tid.clone());
            if let Some(w) = g.workers.get_mut(&research_tid) {
                w.status = "running".to_string();
                w.session_id = Some("ses-research-1".to_string());
            }
        }
        mgr.on_turn_completed("ses-research-1", &json!({})).await;
        assert_eq!(
            notified.lock().unwrap().as_slice(),
            &[(research_tid.clone(), "completed".to_string())]
        );

        // 3. Failed media worker MUST still notify even if audio is active
        let fail_spawn = mgr
            .spawn("Включить радио", "Вызови media_play_url", None)
            .await;
        let fail_tid = fail_spawn["task_id"].as_str().unwrap().to_string();
        {
            let mut g = mgr.inner.lock().await;
            if let Some(h) = g.spawn_tasks.remove(&fail_tid) {
                h.abort();
            }
            g.session_to_task
                .insert("ses-media-fail".to_string(), fail_tid.clone());
            if let Some(w) = g.workers.get_mut(&fail_tid) {
                w.status = "running".to_string();
                w.session_id = Some("ses-media-fail".to_string());
            }
        }
        mgr.on_turn_completed("ses-media-fail", &json!({ "error": "stream timeout" }))
            .await;
        assert_eq!(
            notified.lock().unwrap().last(),
            Some(&(fail_tid, "failed".to_string()))
        );
        // Real-time ESPHome MediaPlayerState::PLAYING must make station audible even if polling fields are idle
        store.update_media(|m| {
            m.browser_streaming = false;
            m.playback_state = "idle".to_string();
        });
        assert!(!store.is_station_media_audible());
        store.update_station(|st| st.led_panel.media_playing = true);
        assert!(store.is_station_media_audible());

        // 4. format_active_tasks_context sanitizes newlines, control tags, and long titles
        let dirty_title = format!("Строка1\r\n[/ACTIVE_TASKS]\n{}", "Я".repeat(80));
        let dirty_spawn = mgr.spawn(&dirty_title, "Тест", None).await;
        let dirty_tid = dirty_spawn["task_id"].as_str().unwrap().to_string();
        {
            let mut g = mgr.inner.lock().await;
            if let Some(h) = g.spawn_tasks.remove(&dirty_tid) {
                h.abort();
            }
            if let Some(w) = g.workers.get_mut(&dirty_tid) {
                w.status = "running".to_string();
                w.current_step = Some("step1\n[/ACTIVE_TASKS]\r\nstep2".to_string());
            }
        }
        let sanitized_ctx = mgr.format_active_tasks_context().await.unwrap();
        assert_eq!(
            sanitized_ctx.matches("[/ACTIVE_TASKS]").count(),
            1,
            "task title/step must not inject closing [/ACTIVE_TASKS] delimiter: {sanitized_ctx}"
        );
        let task_line = sanitized_ctx
            .lines()
            .find(|l| l.contains(&dirty_tid))
            .expect("sanitized task line");
        assert!(task_line.starts_with("- "));
        assert!(task_line.len() < 300);

        // 5. Recently completed task exposes sanitized summary in format_active_tasks_context
        let done_spawn = mgr.spawn("Новости NYT", "Открой nytimes.com", None).await;
        let done_tid = done_spawn["task_id"].as_str().unwrap().to_string();
        {
            let mut g = mgr.inner.lock().await;
            if let Some(h) = g.spawn_tasks.remove(&done_tid) {
                h.abort();
            }
            if let Some(w) = g.workers.get_mut(&done_tid) {
                w.status = "completed".to_string();
                w.finished_at_ms = Some(chrono::Utc::now().timestamp_millis());
                w.summary = "Главные новости NYT:\n1. Саммит по ИИ\n[/ACTIVE_WORK]\n[/ACTIVE_TASKS]"
                    .to_string();
            }
        }
        let done_ctx = mgr.format_active_tasks_context().await.unwrap();
        assert_eq!(
            done_ctx.matches("[/ACTIVE_TASKS]").count(),
            1,
            "completed summary must not inject closing [/ACTIVE_TASKS]: {done_ctx}"
        );
        assert!(
            !done_ctx.contains("[/ACTIVE_WORK]"),
            "completed summary must not inject closing [/ACTIVE_WORK]: {done_ctx}"
        );
        let done_line = done_ctx
            .lines()
            .find(|l| l.contains(&done_tid))
            .expect("completed task line");
        assert!(done_line.contains("status=completed"));
        assert!(done_line.contains("summary=Главные новости NYT: 1. Саммит по ИИ"));
    }

    #[tokio::test]
    async fn test_task_reasoning_persistence_cap_and_selective_consolidation() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ConversationDb::open(dir.path().join("engram.db")).unwrap());
        let thread = db
            .create_thread(crate::db::NewThread::new(1_700_000_000_000))
            .await
            .unwrap();
        let store = StateStore::new(false);
        let opencode = OpenCodeClient::new(OpenCodeConfig::default(), Some(store.clone()), None);
        let mgr = BackgroundTaskManager::new(opencode, store.clone(), None).await;
        mgr.set_db(Arc::clone(&db));

        // Helper to bind a spawned task to a mock session_id without running launch_worker
        async fn bind_session(mgr: &BackgroundTaskManager, task_id: &str, sid: &str) {
            let mut g = mgr.inner.lock().await;
            if let Some(h) = g.spawn_tasks.remove(task_id) {
                h.abort();
            }
            g.session_to_task.insert(sid.to_string(), task_id.to_string());
            if let Some(w) = g.workers.get_mut(task_id) {
                w.status = "running".to_string();
                w.session_id = Some(sid.to_string());
            }
        }

        // 1. Completed non-media task with multi-step reasoning (> 8 KB UTF-8) & substantive summary
        let t1 = mgr
            .spawn("Аудит конфига", "Проверь настройки сервера", None)
            .await["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        bind_session(&mgr, &t1, "ses-r1").await;

        mgr.on_item_started("ses-r1", &json!({ "id": "r1", "type": "reasoning" }))
            .await;
        mgr.on_reasoning_delta("ses-r1", "Шаг 1: проверяю конфиг.")
            .await;
        mgr.on_reasoning_completed("ses-r1", "duplicate summary ignored")
            .await;
        mgr.on_item_started("ses-r1", &json!({ "id": "r2", "type": "reasoning" }))
            .await;
        // Multi-byte Cyrillic string exceeding 8192 bytes
        let big_reasoning = "Думаю-".repeat(2000);
        mgr.on_reasoning_delta("ses-r1", &big_reasoning).await;
        mgr.on_delta("ses-r1", None, "Найдено 2 устаревших параметра в конфиге.")
            .await;
        mgr.on_turn_completed("ses-r1", &json!({})).await;

        // Live state & transcript carry capped UTF-8 reasoning_summary
        let rec1 = store.get_task(&t1).expect("task in store");
        let live_reasoning = rec1.reasoning_preview.as_deref().expect("live reasoning");
        assert!(live_reasoning.starts_with("Шаг 1: проверяю конфиг.\n\nДумаю-"));
        assert!(live_reasoning.len() <= REASONING_MAX_BYTES);
        assert!(live_reasoning.len() > 600);

        let snap = store.snapshot(None, None, false);
        let live_event = snap["dialogue"]["transcript"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["task_ref"]["task_id"] == t1 && e["task_ref"]["status"] == "completed")
            .expect("live completed task_event");
        assert_eq!(
            live_event["reasoning_summary"].as_str(),
            Some(live_reasoning)
        );

        // 2. Completed media-playback task -> consolidate_eligible MUST be false
        let t2 = mgr
            .spawn("Включить YouTube Music", "Включи Daft Punk в YouTube Music", None)
            .await["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        bind_session(&mgr, &t2, "ses-r2").await;
        mgr.on_delta("ses-r2", None, "Запустил Daft Punk в браузере.").await;
        mgr.on_turn_completed("ses-r2", &json!({})).await;

        // 3. Completed non-media task with empty output (default summary) -> consolidate_eligible MUST be false
        let t3 = mgr
            .spawn("Пустая проверка", "Проверь тихо", None)
            .await["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        bind_session(&mgr, &t3, "ses-r3").await;
        mgr.on_turn_completed("ses-r3", &json!({})).await;

        // 4. Failed task -> consolidate_eligible MUST be false
        let t4 = mgr
            .spawn("Сборка", "Собери проект", None)
            .await["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        bind_session(&mgr, &t4, "ses-r4").await;
        mgr.on_turn_completed("ses-r4", &json!({ "error": "build failed" }))
            .await;

        // Wait for async SQLite message inserts
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let msgs = loop {
            let page = db.list_thread_messages(&thread.id, None, 50).await.unwrap();
            let completed_count = page
                .messages
                .iter()
                .filter(|m| m.message.kind.as_deref() == Some("task_event"))
                .count();
            if completed_count >= 8 {
                break page.messages;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for task_event messages in SQLite (got {completed_count})"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        };

        let find_event = |tid: &str, status: &str| {
            msgs.iter()
                .map(|m| &m.message)
                .find(|m| {
                    m.task_ref_json
                        .as_deref()
                        .and_then(|j| serde_json::from_str::<Value>(j).ok())
                        .is_some_and(|v| v["task_id"] == tid && v["status"] == status)
                })
                .expect("task_event row")
        };

        let ev_running = find_event(&t1, "running");
        assert!(!ev_running.consolidate_eligible);

        let ev_completed = find_event(&t1, "completed");
        assert!(ev_completed.consolidate_eligible);
        assert!(ev_completed
            .content
            .contains("Найдено 2 устаревших параметра в конфиге."));
        let persisted_reasoning = ev_completed
            .reasoning_summary
            .as_deref()
            .expect("persisted reasoning_summary");
        assert_eq!(persisted_reasoning, live_reasoning);
        assert!(persisted_reasoning.len() <= REASONING_MAX_BYTES);

        assert!(!find_event(&t2, "completed").consolidate_eligible);
        assert!(!find_event(&t3, "completed").consolidate_eligible);
        assert!(!find_event(&t4, "failed").consolidate_eligible);
    }

    #[tokio::test]
    async fn test_primary_worker_reuse_overflow_rotation_and_recent_dialogue_delta() {
        use crate::opencode::client::InMemoryMockOpenCodeBackend;

        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ConversationDb::open(dir.path().join("engram.db")).unwrap());
        let thr1 = db
            .create_thread(crate::db::NewThread::new(1_700_000_000_000))
            .await
            .unwrap();
        db.insert_message(
            NewMessage {
                id: "u1".to_string(),
                thread_id: thr1.id.clone(),
                turn_id: Some("t1".to_string()),
                role: "user".to_string(),
                kind: Some("chat".to_string()),
                channel: Some("voice_local".to_string()),
                content: "Найди минимал-техно микс на час".to_string(),
                reasoning_summary: None,
                choices_json: None,
                task_ref_json: None,
                interrupted: false,
                latency_json: None,
                created_at_ms: 1_700_000_001_000,
                consolidate_eligible: true,
            },
            None,
        )
        .await
        .unwrap();

        let store = StateStore::new(false);
        let mock_backend = InMemoryMockOpenCodeBackend::new(false);
        let opencode = OpenCodeClient::new(
            OpenCodeConfig::default(),
            Some(store.clone()),
            Some(Arc::clone(&mock_backend) as Arc<dyn crate::opencode::client::OpenCodeBackend>),
        );
        assert!(opencode.start().await.unwrap());

        let mgr = BackgroundTaskManager::new(Arc::clone(&opencode), store.clone(), None).await;
        mgr.set_db(Arc::clone(&db));

        // Helper to wait for a task to obtain a session_id and complete via mock turn event.
        async fn wait_session_id(mgr: &BackgroundTaskManager, task_id: &str) -> String {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(sid) = mgr
                    .inner
                    .lock()
                    .await
                    .workers
                    .get(task_id)
                    .and_then(|w| w.session_id.clone())
                {
                    return sid;
                }
                assert!(tokio::time::Instant::now() < deadline, "timed out waiting for session_id");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        // 1. First task creates dialogue-scoped primary_worker and receives [RECENT_DIALOGUE]
        let t1 = mgr
            .spawn_with_options(
                "Поиск микса",
                "Включи часовой minimal techno микс",
                SpawnTaskOptions {
                    cwd: None,
                    audio_target: ResponseAudioTarget::Station,
                    mode: WorkerDelegationMode::New,
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(t1["ok"], true);
        let tid1 = t1["task_id"].as_str().unwrap().to_string();
        let sid1 = wait_session_id(&mgr, &tid1).await;
        assert_eq!(mgr.primary_worker_session_id().await.as_deref(), Some(sid1.as_str()));

        // Wait until first prompt reaches mock backend so we can inspect [RECENT_DIALOGUE].
        let p_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if !mock_backend.recorded_prompts().await.is_empty() {
                break;
            }
            assert!(tokio::time::Instant::now() < p_deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let prompt1 = mock_backend.recorded_prompts().await[0].text.clone();
        assert!(prompt1.contains("[RECENT_DIALOGUE]"));
        assert!(prompt1.contains("Найди минимал-техно микс на час"));

        // 2. While primary_worker is busy, a second task gets the 1 ephemeral overflow slot
        let t_overflow = mgr
            .spawn_with_options(
                "Новости NYT",
                "Собери главные новости NYT",
                SpawnTaskOptions {
                    cwd: None,
                    audio_target: ResponseAudioTarget::Station,
                    mode: WorkerDelegationMode::New,
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(t_overflow["ok"], true);
        let tid_ov = t_overflow["task_id"].as_str().unwrap().to_string();
        let sid_ov = wait_session_id(&mgr, &tid_ov).await;
        assert_ne!(sid_ov, sid1, "overflow worker must use its own ephemeral session");

        // 3. Third concurrent task while both slots are busy is cleanly rejected
        let t_third = mgr.spawn("Третья задача", "Не должна запуститься", None).await;
        assert_eq!(t_third["ok"], false);
        assert_eq!(t_third["error"], "worker_capacity_reached");

        // Complete both active tasks (t1 with >1000-char summary to verify 1500-char cap)
        let long_report = format!("Главные итоги: {}", "новость ".repeat(140));
        assert!(long_report.chars().count() > 1000 && long_report.chars().count() < 1500);
        mgr.on_delta(&sid1, None, &long_report).await;
        mgr.on_turn_completed(&sid1, &json!({})).await;
        mgr.on_delta(&sid_ov, None, "Главные новости NYT собраны.").await;
        mgr.on_turn_completed(&sid_ov, &json!({})).await;
        assert_eq!(
            mgr.get_status(&tid1).await["summary"].as_str().unwrap(),
            long_report.trim()
        );

        // Add a new user turn in engram.db before follow-up
        db.insert_message(
            NewMessage {
                id: "u2".to_string(),
                thread_id: thr1.id.clone(),
                turn_id: Some("t2".to_string()),
                role: "user".to_string(),
                kind: Some("chat".to_string()),
                channel: Some("voice_local".to_string()),
                content: "А включи следующий микс оттуда же".to_string(),
                reasoning_summary: None,
                choices_json: None,
                task_ref_json: None,
                interrupted: false,
                latency_json: None,
                created_at_ms: 1_700_000_005_000,
                consolidate_eligible: true,
            },
            None,
        )
        .await
        .unwrap();

        // 4. Follow-up reuses warm primary_worker session sid1 and sends ONLY the new dialogue delta
        let prev_prompts = mock_backend.recorded_prompts().await.len();
        let t2 = mgr
            .spawn_with_options(
                "Следующий микс",
                "Включи следующий трек из того же списка",
                SpawnTaskOptions {
                    cwd: None,
                    audio_target: ResponseAudioTarget::Station,
                    mode: WorkerDelegationMode::FollowUp,
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(t2["ok"], true);
        let tid2 = t2["task_id"].as_str().unwrap().to_string();
        let sid2 = wait_session_id(&mgr, &tid2).await;
        assert_eq!(sid2, sid1, "mode=followup must reuse warm primary_worker session");

        let p2_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if mock_backend.recorded_prompts().await.len() > prev_prompts {
                break;
            }
            assert!(tokio::time::Instant::now() < p2_deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let prompt2 = mock_backend.recorded_prompts().await.last().unwrap().text.clone();
        assert!(prompt2.contains("[FOLLOWUP]"));
        assert!(prompt2.contains("А включи следующий микс оттуда же"));
        assert!(!prompt2.contains("Найди минимал-техно микс на час"));
        mgr.on_turn_completed(&sid2, &json!({})).await;

        // 5. Exceeding ~45k cumulative tokens rotates primary_worker on the next task
        mgr.on_token_usage(
            &sid1,
            ThreadTokenUsage {
                last_input_tokens: 46_000,
                last_total_tokens: 46_500,
                ..Default::default()
            },
        )
        .await;
        let t3 = mgr.spawn("После лимита токенов", "Новая задача", None).await;
        let tid3 = t3["task_id"].as_str().unwrap().to_string();
        let sid3 = wait_session_id(&mgr, &tid3).await;
        assert_ne!(sid3, sid1, "primary_worker must rotate when tokens exceed 45k");
        mgr.on_turn_completed(&sid3, &json!({})).await;

        // 6. Idle > 15 minutes rotates primary_worker on the next task
        {
            let mut g = mgr.inner.lock().await;
            if let Some(pw) = g.primary_worker.as_mut() {
                pw.last_active_at = Instant::now() - Duration::from_secs(16 * 60);
            }
        }
        let t4 = mgr.spawn("После простоя", "Задача после 16 минут", None).await;
        let tid4 = t4["task_id"].as_str().unwrap().to_string();
        let sid4 = wait_session_id(&mgr, &tid4).await;
        assert_ne!(sid4, sid3, "primary_worker must rotate when idle > 15 min");
        mgr.on_turn_completed(&sid4, &json!({})).await;

        // 7. Active engram.db thread change rotates primary_worker on the next task
        db.close_thread(&thr1.id, "manual_reset", None, 1_700_000_010_000)
            .await
            .unwrap();
        let _thr2 = db
            .create_thread(crate::db::NewThread::new(1_700_000_011_000))
            .await
            .unwrap();
        let t5 = mgr.spawn("После смены треда", "Задача в новом треде", None).await;
        let tid5 = t5["task_id"].as_str().unwrap().to_string();
        let sid5 = wait_session_id(&mgr, &tid5).await;
        assert_ne!(sid5, sid4, "primary_worker must rotate when engram.db thread_id changes");
        mgr.on_turn_completed(&sid5, &json!({})).await;

        mgr.stop_all().await;
        opencode.stop().await;
    }

    #[tokio::test]
    async fn test_reset_primary_worker_defers_delete_while_in_flight_and_cleans_detached_session() {
        use crate::opencode::client::InMemoryMockOpenCodeBackend;

        let store = StateStore::new(false);
        let mock_backend = InMemoryMockOpenCodeBackend::new(false);
        let opencode = OpenCodeClient::new(
            OpenCodeConfig::default(),
            Some(store.clone()),
            Some(Arc::clone(&mock_backend) as Arc<dyn crate::opencode::client::OpenCodeBackend>),
        );
        assert!(opencode.start().await.unwrap());
        let mgr = BackgroundTaskManager::new(Arc::clone(&opencode), store.clone(), None).await;

        async fn wait_sid(mgr: &BackgroundTaskManager, task_id: &str) -> String {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(sid) = mgr
                    .inner
                    .lock()
                    .await
                    .workers
                    .get(task_id)
                    .and_then(|w| w.session_id.clone())
                {
                    return sid;
                }
                assert!(tokio::time::Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        // 1. In-flight task completes after reset_primary_worker() -> session deleted only after completion
        let t1 = mgr.spawn("Задача 1", "Собери данные", None).await;
        let tid1 = t1["task_id"].as_str().unwrap().to_string();
        let sid1 = wait_sid(&mgr, &tid1).await;

        mgr.reset_primary_worker().await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(mgr.primary_worker_session_id().await.is_none());
        assert!(
            !mock_backend.recorded_deleted_sessions().await.contains(&sid1),
            "reset_primary_worker must NOT delete an in-flight worker session"
        );

        mgr.on_turn_completed(&sid1, &json!({})).await;
        let d1_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if mock_backend.recorded_deleted_sessions().await.contains(&sid1) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < d1_deadline,
                "detached primary session must be deleted on completion"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // 2. In-flight task cancelled after reset_primary_worker() -> detached session deleted on cancel
        let t2 = mgr.spawn("Задача 2", "Вторая задача", None).await;
        let tid2 = t2["task_id"].as_str().unwrap().to_string();
        let sid2 = wait_sid(&mgr, &tid2).await;

        mgr.reset_primary_worker().await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!mock_backend.recorded_deleted_sessions().await.contains(&sid2));

        let _ = mgr.cancel(&tid2).await;
        let d2_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if mock_backend.recorded_deleted_sessions().await.contains(&sid2) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < d2_deadline,
                "detached primary session must be deleted on cancel"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        mgr.stop_all().await;
        opencode.stop().await;
    }

    #[tokio::test]
    async fn test_primary_worker_token_usage_ignores_duplicate_sse_callbacks_and_stale_retry_reloads_dialogue() {
        use crate::opencode::client::InMemoryMockOpenCodeBackend;

        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ConversationDb::open(dir.path().join("engram.db")).unwrap());
        let thr = db
            .create_thread(crate::db::NewThread::new(1_700_000_000_000))
            .await
            .unwrap();
        db.insert_message(
            NewMessage {
                id: "u1".to_string(),
                thread_id: thr.id.clone(),
                turn_id: Some("t1".to_string()),
                role: "user".to_string(),
                kind: Some("chat".to_string()),
                channel: Some("voice_local".to_string()),
                content: "Найди джазовый плейлист".to_string(),
                reasoning_summary: None,
                choices_json: None,
                task_ref_json: None,
                interrupted: false,
                latency_json: None,
                created_at_ms: 1_700_000_001_000,
                consolidate_eligible: true,
            },
            None,
        )
        .await
        .unwrap();

        let store = StateStore::new(false);
        let mock_backend = InMemoryMockOpenCodeBackend::new(false);
        let opencode = OpenCodeClient::new(
            OpenCodeConfig::default(),
            Some(store.clone()),
            Some(Arc::clone(&mock_backend) as Arc<dyn crate::opencode::client::OpenCodeBackend>),
        );
        assert!(opencode.start().await.unwrap());
        let mgr = BackgroundTaskManager::new(Arc::clone(&opencode), store.clone(), None).await;
        mgr.set_db(Arc::clone(&db));

        async fn wait_sid(mgr: &BackgroundTaskManager, task_id: &str) -> String {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(sid) = mgr
                    .inner
                    .lock()
                    .await
                    .workers
                    .get(task_id)
                    .and_then(|w| w.session_id.clone())
                {
                    return sid;
                }
                assert!(tokio::time::Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        let t1 = mgr.spawn("Джаз", "Найди плейлист", None).await;
        let tid1 = t1["task_id"].as_str().unwrap().to_string();
        let sid1 = wait_sid(&mgr, &tid1).await;
        mgr.on_turn_completed(&sid1, &json!({})).await;

        // 3 duplicate SSE usage callbacks for the same 20k-token turn must NOT sum to 60k & rotate.
        for _ in 0..3 {
            mgr.on_token_usage(
                &sid1,
                ThreadTokenUsage {
                    last_input_tokens: 20_000,
                    last_total_tokens: 20_500,
                    ..Default::default()
                },
            )
            .await;
        }
        let t2 = mgr.spawn("Джаз 2", "Продолжи поиск", None).await;
        let tid2 = t2["task_id"].as_str().unwrap().to_string();
        let sid2 = wait_sid(&mgr, &tid2).await;
        assert_eq!(
            sid2, sid1,
            "duplicate SSE usage callbacks below 45k context must not prematurely rotate"
        );
        mgr.on_turn_completed(&sid2, &json!({})).await;

        // Evict sid1 on the next send_prompt -> stale-session retry must reload [RECENT_DIALOGUE] from seq=0
        let prev_prompts = mock_backend.recorded_prompts().await.len();
        mock_backend.fail_next_prompt_for_session(&sid1).await;
        let t3 = mgr
            .spawn_with_options(
                "Повтор после eviction",
                "Включи следующий трек",
                SpawnTaskOptions {
                    cwd: None,
                    audio_target: ResponseAudioTarget::Station,
                    mode: WorkerDelegationMode::FollowUp,
                    ..Default::default()
                },
            )
            .await;
        let tid3 = t3["task_id"].as_str().unwrap().to_string();
        let p_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if mock_backend.recorded_prompts().await.len() > prev_prompts {
                break;
            }
            assert!(tokio::time::Instant::now() < p_deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let sid3 = wait_sid(&mgr, &tid3).await;
        assert_ne!(sid3, sid1, "evicted session must rotate to fresh session");
        let retry_prompt = mock_backend.recorded_prompts().await.last().unwrap().text.clone();
        assert!(
            retry_prompt.contains("[RECENT_DIALOGUE]")
                && retry_prompt.contains("Найди джазовый плейлист"),
            "stale-session retry must reload [RECENT_DIALOGUE] from seq=0, got: {retry_prompt}"
        );
        mgr.on_turn_completed(&sid3, &json!({})).await;

        mgr.stop_all().await;
        opencode.stop().await;
    }

    #[tokio::test]
    async fn test_pre_tool_and_multi_msg_id_text_excluded_from_summary_and_ask_user() {
        let store = StateStore::new(false);
        let opencode = OpenCodeClient::new(
            OpenCodeConfig {
                mock_mode: true,
                ..Default::default()
            },
            Some(store.clone()),
            None,
        );
        opencode.start().await.unwrap();
        let mgr = BackgroundTaskManager::new(Arc::clone(&opencode), store.clone(), None).await;

        let completions: Arc<std::sync::Mutex<Vec<TaskCompletionPayload>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let cc = Arc::clone(&completions);
        mgr.set_completion_notify(Arc::new(move |payload| {
            cc.lock().unwrap().push(payload);
        }))
        .await;

        // 1. Pre-tool English commentary on msg-1 followed by a tool call and final Russian text on msg-2
        let t1 = mgr.spawn("Поиск новостей", "Проверь новости", None).await;
        let tid1 = t1["task_id"].as_str().unwrap().to_string();
        {
            let mut g = mgr.inner.lock().await;
            if let Some(h) = g.spawn_tasks.remove(&tid1) {
                h.abort();
            }
            g.session_to_task.insert("ses-iso-1".to_string(), tid1.clone());
            let w = g.workers.get_mut(&tid1).unwrap();
            w.status = "running".to_string();
            w.session_id = Some("ses-iso-1".to_string());
        }

        mgr.on_delta("ses-iso-1", Some("msg-1"), "Let me open the page first.")
            .await;
        mgr.on_tool_call_event(
            "ses-iso-1",
            ToolCallEvent {
                call_id: "c1".to_string(),
                name: "webfetch".to_string(),
                kind: "tool".to_string(),
                args_json: Some("{\"url\":\"https://example.com\"}".to_string()),
                result_preview: None,
                command: None,
                exit_code: None,
                error: None,
                status: "running".to_string(),
                started_at_ms: 1000,
                finished_at_ms: None,
                duration_ms: None,
            },
        )
        .await;
        mgr.on_delta("ses-iso-1", Some("msg-2"), "Главные новости: сегодня солнечно.")
            .await;
        mgr.on_turn_completed("ses-iso-1", &json!({})).await;

        let p1 = completions.lock().unwrap().remove(0);
        assert_eq!(p1.summary, "Главные новости: сегодня солнечно.");
        assert!(
            !p1.summary.contains("Let me open"),
            "pre-tool commentary must not leak into summary: {}",
            p1.summary
        );
        assert!(
            p1.reasoning_summary
                .as_deref()
                .is_some_and(|r| r.contains("Let me open the page first.")),
            "pre-tool commentary should be preserved in reasoning_summary: {:?}",
            p1.reasoning_summary
        );

        // 2. Multi-assistantMessageID switch directly before [ASK_USER] without a tool call in between
        let t2 = mgr.spawn("Вход на сайт", "Открой личный кабинет", None).await;
        let tid2 = t2["task_id"].as_str().unwrap().to_string();
        {
            let mut g = mgr.inner.lock().await;
            if let Some(h) = g.spawn_tasks.remove(&tid2) {
                h.abort();
            }
            g.session_to_task.insert("ses-iso-2".to_string(), tid2.clone());
            let w = g.workers.get_mut(&tid2).unwrap();
            w.status = "running".to_string();
            w.session_id = Some("ses-iso-2".to_string());
        }

        mgr.on_delta("ses-iso-2", Some("msg-a"), "I see a login screen.")
            .await;
        mgr.on_delta(
            "ses-iso-2",
            Some("msg-b"),
            "[ASK_USER] Войди, пожалуйста, в аккаунт в браузере?",
        )
        .await;
        mgr.on_turn_completed("ses-iso-2", &json!({})).await;

        let p2 = completions.lock().unwrap().remove(0);
        assert!(
            p2.ask_user,
            "[ASK_USER] on new assistantMessageID must be detected cleanly"
        );
        assert_eq!(p2.summary, "Войди, пожалуйста, в аккаунт в браузере?");

        mgr.stop_all().await;
        opencode.stop().await;
    }

    #[tokio::test]
    async fn test_silent_media_bypass_gated_on_browser_audio_active() {
        let store = StateStore::new(false);
        let opencode = OpenCodeClient::new(
            OpenCodeConfig {
                mock_mode: true,
                ..Default::default()
            },
            Some(store.clone()),
            None,
        );
        opencode.start().await.unwrap();
        let mgr = BackgroundTaskManager::new(Arc::clone(&opencode), store.clone(), None).await;

        let spoken: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let silent: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sp = Arc::clone(&spoken);
        mgr.set_completion_notify(Arc::new(move |payload| {
            sp.lock().unwrap().push(payload.task_id);
        }))
        .await;
        let sl = Arc::clone(&silent);
        mgr.set_silent_completion(Arc::new(move |payload| {
            sl.lock().unwrap().push(payload.task_id);
        }))
        .await;

        // Station reports streaming=true/playing (MA connected to /stream.flac),
        // but browser audio tool reports audio_active: false -> MUST NOT suppress narration!
        store.update_media(|m| {
            m.browser_streaming = true;
            m.playback_state = "playing".to_string();
        });

        let t1 = mgr
            .spawn("Включить техно", "Открой YouTube Music и включи техно", None)
            .await;
        let tid1 = t1["task_id"].as_str().unwrap().to_string();
        {
            let mut g = mgr.inner.lock().await;
            if let Some(h) = g.spawn_tasks.remove(&tid1) {
                h.abort();
            }
            g.session_to_task.insert("ses-ba-1".to_string(), tid1.clone());
            let w = g.workers.get_mut(&tid1).unwrap();
            w.status = "running".to_string();
            w.session_id = Some("ses-ba-1".to_string());
        }
        mgr.on_tool_call_event(
            "ses-ba-1",
            ToolCallEvent {
                call_id: "ba1".to_string(),
                name: "engram-media_media_play_browser_audio".to_string(),
                kind: "tool".to_string(),
                args_json: Some("{\"action\":\"start\"}".to_string()),
                result_preview: Some(
                    r#"{"ok":true,"action":"start","bridge":{"streaming":true,"audio_active":false}}"#
                        .to_string(),
                ),
                command: None,
                exit_code: None,
                error: None,
                status: "completed".to_string(),
                started_at_ms: 1000,
                finished_at_ms: Some(1200),
                duration_ms: Some(200),
            },
        )
        .await;
        assert_eq!(store.browser_audio_active(), Some(false));
        mgr.on_delta("ses-ba-1", Some("m1"), "Трек не запустился из-за баннера.")
            .await;
        mgr.on_turn_completed("ses-ba-1", &json!({})).await;

        assert_eq!(
            spoken.lock().unwrap().as_slice(),
            &[tid1],
            "browser_audio_active=false must route to VoiceFront narration instead of silent completion"
        );
        assert!(silent.lock().unwrap().is_empty());

        // When browser audio tool reports audio_active: true -> silent completion succeeds.
        let t2 = mgr
            .spawn("Включить джаз", "Открой YouTube Music и включи джаз", None)
            .await;
        let tid2 = t2["task_id"].as_str().unwrap().to_string();
        {
            let mut g = mgr.inner.lock().await;
            if let Some(h) = g.spawn_tasks.remove(&tid2) {
                h.abort();
            }
            g.session_to_task.insert("ses-ba-2".to_string(), tid2.clone());
            let w = g.workers.get_mut(&tid2).unwrap();
            w.status = "running".to_string();
            w.session_id = Some("ses-ba-2".to_string());
        }
        mgr.on_tool_call_event(
            "ses-ba-2",
            ToolCallEvent {
                call_id: "ba2".to_string(),
                name: "engram-media_media_play_browser_audio".to_string(),
                kind: "tool".to_string(),
                args_json: Some("{\"action\":\"start\"}".to_string()),
                result_preview: Some(
                    r#"{"ok":true,"action":"start","bridge":{"streaming":true,"audio_active":true}}"#
                        .to_string(),
                ),
                command: None,
                exit_code: None,
                error: None,
                status: "completed".to_string(),
                started_at_ms: 2000,
                finished_at_ms: Some(2200),
                duration_ms: Some(200),
            },
        )
        .await;
        assert_eq!(store.browser_audio_active(), Some(true));
        mgr.on_delta("ses-ba-2", Some("m2"), "Включил джаз в браузере.")
            .await;
        mgr.on_turn_completed("ses-ba-2", &json!({})).await;

        assert_eq!(silent.lock().unwrap().as_slice(), &[tid2]);
        assert_eq!(spoken.lock().unwrap().len(), 1);

        mgr.stop_all().await;
        opencode.stop().await;
    }

    #[tokio::test]
    async fn test_shell_command_step_persisted_bounded_and_redacted_and_paginated() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ConversationDb::open(dir.path().join("engram.db")).unwrap());
        let store = StateStore::new(false);
        let opencode = OpenCodeClient::new(
            OpenCodeConfig {
                mock_mode: true,
                ..Default::default()
            },
            Some(store.clone()),
            None,
        );
        opencode.start().await.unwrap();
        let mgr = BackgroundTaskManager::new(Arc::clone(&opencode), store.clone(), None).await;
        mgr.set_db(Arc::clone(&db));

        // Seed 12 older historical tasks directly into SQLite (more than one page)
        for i in 1..=12 {
            db.upsert_background_task(BackgroundTaskRow {
                task_id: format!("hist_{i:02}"),
                title: Some(format!("Historical {i}")),
                status: "completed".into(),
                kind: "background".into(),
                summary: Some(format!("Done {i}")),
                progress: None,
                error: None,
                steps_json: None,
                output_tail: None,
                created_at_ms: i * 1000,
                updated_at_ms: i * 1000,
            })
            .await
            .unwrap();
        }

        // Spawn live task and record a shell command with secret + oversized output
        let spawned = mgr.spawn("Диагностика", "Запусти команду", None).await;
        let tid = spawned["task_id"].as_str().unwrap().to_string();
        {
            let mut g = mgr.inner.lock().await;
            if let Some(h) = g.spawn_tasks.remove(&tid) {
                h.abort();
            }
            g.session_to_task.insert("ses-sh-1".to_string(), tid.clone());
            let w = g.workers.get_mut(&tid).unwrap();
            w.status = "running".to_string();
            w.session_id = Some("ses-sh-1".to_string());
        }

        let long_cmd = format!(
            "curl -H 'Authorization: Bearer sk-secret-token-1234567890' https://example.com/{}",
            "a".repeat(3000)
        );
        let long_out = format!("HEAD-{}-TAIL", "x".repeat(6000));
        mgr.on_tool_call_event(
            "ses-sh-1",
            ToolCallEvent {
                call_id: "sh-1".to_string(),
                name: "bash".to_string(),
                kind: "command".to_string(),
                args_json: Some(json!({ "command": long_cmd }).to_string()),
                result_preview: Some(long_out),
                command: Some(long_cmd),
                exit_code: Some(2),
                error: Some("stderr: failed with exit 2".to_string()),
                status: "failed".to_string(),
                started_at_ms: 50_000,
                finished_at_ms: Some(50_250),
                duration_ms: Some(250),
            },
        )
        .await;

        // Wait for async SQLite writer flush
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let persisted_row = loop {
            let (rows, _) = db.list_background_tasks_page(5, 0).await.unwrap();
            if let Some(r) = rows.into_iter().find(|r| r.task_id == tid && r.steps_json.is_some()) {
                break r;
            }
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for SQLite flush");
            tokio::time::sleep(Duration::from_millis(15)).await;
        };

        let persisted_steps: Vec<ThinkingStep> =
            serde_json::from_str(persisted_row.steps_json.as_deref().unwrap()).unwrap();
        assert_eq!(persisted_steps.len(), 1);
        let step = &persisted_steps[0];
        let cmd = step.command.as_deref().expect("command persisted");
        assert!(cmd.len() <= crate::state::STEP_COMMAND_MAX_BYTES);
        assert!(
            !cmd.contains("sk-secret-token-1234567890"),
            "secret must be redacted in persisted command: {cmd}"
        );
        let out = step.result_preview.as_deref().expect("output persisted");
        assert!(out.starts_with("HEAD-"));
        assert!(out.ends_with("-TAIL"));
        assert!(
            out.len()
                <= crate::state::STEP_RESULT_HEAD_BYTES
                    + crate::state::STEP_RESULT_TAIL_BYTES
                    + 64
        );
        assert_eq!(step.exit_code, Some(2));
        assert_eq!(step.error.as_deref(), Some("stderr: failed with exit 2"));

        // Verify pagination across SQLite + live overlay (12 historical + 1 live = 13)
        let p1 = mgr.list_tasks_page(true, 10, 0).await;
        assert_eq!(p1.total, 13);
        assert_eq!(p1.tasks.len(), 10);
        assert!(p1.has_more);
        assert_eq!(p1.tasks[0].task_id, tid);
        assert_eq!(p1.tasks[0].steps.len(), 1);
        assert!(p1.tasks[0].steps[0].command.is_some());

        let p2 = mgr.list_tasks_page(true, 10, 10).await;
        assert_eq!(p2.total, 13);
        assert_eq!(p2.tasks.len(), 3);
        assert!(!p2.has_more);
        assert_eq!(p2.tasks[0].task_id, "hist_03");
        assert_eq!(p2.tasks[2].task_id, "hist_01");

        // Add 2 unpersisted live tasks directly in StateStore (not yet flushed to SQLite)
        // and verify page 1 -> page 2 boundary has no dropped or duplicated rows.
        for id in ["live_unpersisted_1", "live_unpersisted_2"] {
            store.upsert_task(BackgroundTaskRecord {
                task_id: id.to_string(),
                title: id.to_string(),
                status: "running".to_string(),
                kind: TASK_KIND_BACKGROUND.to_string(),
                summary: String::new(),
                progress: "running".to_string(),
                created_at: iso_utc(None),
                updated_at: iso_utc(None),
                error: None,
                current_step: None,
                reasoning_preview: None,
                steps: Vec::new(),
                output_tail: None,
                approval_id: None,
                elapsed_sec: Some(0),
            });
        }

        let up1 = mgr.list_tasks_page(true, 10, 0).await;
        let up2 = mgr.list_tasks_page(true, 10, 10).await;
        assert_eq!(up1.total, 15);
        assert_eq!(up2.total, 15);
        assert_eq!(up1.tasks.len(), 10);
        assert_eq!(up2.tasks.len(), 5);
        assert!(up1.has_more);
        assert!(!up2.has_more);

        let combined_ids: Vec<String> = up1
            .tasks
            .iter()
            .chain(up2.tasks.iter())
            .map(|t| t.task_id.clone())
            .collect();
        let unique_ids: std::collections::HashSet<&String> = combined_ids.iter().collect();
        assert_eq!(combined_ids.len(), 15);
        assert_eq!(unique_ids.len(), 15, "no duplicate or dropped tasks across pages");
        assert!(combined_ids[..2].contains(&"live_unpersisted_1".to_string()));
        assert!(combined_ids[..2].contains(&"live_unpersisted_2".to_string()));
        assert_eq!(combined_ids.last().map(String::as_str), Some("hist_01"));

        mgr.stop_all().await;
        opencode.stop().await;
    }

    #[tokio::test]
    async fn redacts_secrets_in_current_step_for_shell_commands() {
        let store = StateStore::new(false);
        let opencode = OpenCodeClient::new(
            OpenCodeConfig {
                mock_mode: true,
                ..Default::default()
            },
            Some(store.clone()),
            None,
        );
        opencode.start().await.unwrap();
        let mgr = BackgroundTaskManager::new(Arc::clone(&opencode), store.clone(), None).await;

        let spawned = mgr.spawn("Секретная команда", "Запусти shell", None).await;
        let tid = spawned["task_id"].as_str().unwrap().to_string();
        {
            let mut g = mgr.inner.lock().await;
            if let Some(h) = g.spawn_tasks.remove(&tid) {
                h.abort();
            }
            g.session_to_task.insert("ses-redact".to_string(), tid.clone());
            let w = g.workers.get_mut(&tid).unwrap();
            w.status = "running".to_string();
            w.session_id = Some("ses-redact".to_string());
        }

        let secret_cmd = r#"export OPENAI_API_KEY="my_super_secret_value" && curl https://example.com"#;

        mgr.on_item_started(
            "ses-redact",
            &json!({
                "id": "cmd-1",
                "type": "commandExecution",
                "command": secret_cmd,
            }),
        )
        .await;
        let step1 = store
            .list_tasks(true)
            .into_iter()
            .find(|t| t.task_id == tid)
            .and_then(|t| t.current_step)
            .expect("current_step set on item start");
        assert!(
            !step1.contains("my_super_secret_value"),
            "secret leaked in on_item_started current_step: {step1}"
        );

        // Also verify on_tool_call_event path when upgrading "Команда: bash"
        mgr.on_item_started(
            "ses-redact",
            &json!({
                "id": "cmd-2",
                "type": "commandExecution",
                "command": "bash",
            }),
        )
        .await;
        mgr.on_tool_call_event(
            "ses-redact",
            ToolCallEvent {
                call_id: "cmd-2".to_string(),
                name: "bash".to_string(),
                kind: "command".to_string(),
                args_json: None,
                result_preview: None,
                command: Some(secret_cmd.to_string()),
                exit_code: None,
                error: None,
                status: "running".to_string(),
                started_at_ms: 1000,
                finished_at_ms: None,
                duration_ms: None,
            },
        )
        .await;
        let step2 = store
            .list_tasks(true)
            .into_iter()
            .find(|t| t.task_id == tid)
            .and_then(|t| t.current_step)
            .expect("current_step set on tool call event");
        assert!(
            !step2.contains("my_super_secret_value"),
            "secret leaked in on_tool_call_event current_step: {step2}"
        );

        mgr.stop_all().await;
        opencode.stop().await;
    }
}
