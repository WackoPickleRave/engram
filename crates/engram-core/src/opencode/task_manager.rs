use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
use tracing::{info, warn};
use uuid::Uuid;

use crate::db::{BackgroundTaskRow, ConversationDb, NewMessage};
use crate::dialogue::fsm::ResponseAudioTarget;
use crate::opencode::client::{
    describe_started_item, OpenCodeClient, PromptDelivery, PromptOptions, AGENT_WORKER,
};
use crate::state::{
    complete_thinking_step, iso_utc, tail_utf8_bytes, truncate_utf8_bytes, unix_ms_now,
    BackgroundTaskRecord, StateStore, TaskEventRef, ThinkingStep, ThinkingStepKind,
    ThinkingStepStatus, TranscriptKind,
};

pub const WORKER_INSTRUCTIONS: &str = "Выполни делегированную задачу автономно и без лишних шагов. \
    В конце верни краткий result_summary на русском (1–3 предложения с конкретным итогом) \
    для мягкого голосового уведомления владельца.";

pub type NotifyCallback = Arc<dyn Fn(&str, &str, &str, &str) + Send + Sync>;
pub type TargetedNotifyCallback =
    Arc<dyn Fn(&str, &str, &str, &str, ResponseAudioTarget) + Send + Sync>;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTaskSummary {
    pub task_id: String,
    pub title: String,
    pub status: String,
    pub current_step: Option<String>,
    pub elapsed_sec: u64,
}

// shortcut: media worker detection uses tool-call match plus keyword fallback, upgrade to explicit task category on task_spawn if more silent categories are added
fn is_media_playback_tool(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("media_play_browser_audio")
        || lower.contains("media_search_and_play")
        || lower.contains("media_play_url")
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

#[derive(Clone)]
struct WorkerRuntime {
    task_id: String,
    title: String,
    prompt: String,
    cwd: Option<String>,
    audio_target: ResponseAudioTarget,
    session_id: Option<String>,
    turn_id: Option<String>,
    status: String,
    output_chunks: Vec<String>,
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
    last_db_sync_at: Option<Instant>,
}

impl WorkerRuntime {
    fn elapsed_sec(&self, now_ms: i64) -> u64 {
        let end_ms = self.finished_at_ms.unwrap_or(now_ms);
        ((end_ms - self.created_at_ms).max(0) / 1000) as u64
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
}

struct TaskManagerInner {
    workers: HashMap<String, WorkerRuntime>,
    session_to_task: HashMap<String, String>,
    spawn_tasks: HashMap<String, JoinHandle<()>>,
    on_notify: Option<NotifyCallback>,
    on_notify_targeted: Option<TargetedNotifyCallback>,
}

pub struct BackgroundTaskManager {
    opencode: Arc<OpenCodeClient>,
    state: StateStore,
    db: Arc<std::sync::RwLock<Option<Arc<ConversationDb>>>>,
    db_tx: Arc<std::sync::RwLock<Option<mpsc::UnboundedSender<BackgroundTaskRow>>>>,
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
            inner: Arc::new(Mutex::new(TaskManagerInner {
                workers: HashMap::new(),
                session_to_task: HashMap::new(),
                spawn_tasks: HashMap::new(),
                on_notify,
                on_notify_targeted: None,
            })),
        });

        let m1 = Arc::clone(&mgr);
        opencode
            .on_agent_delta(Arc::new(move |sid, _turn_id, delta| {
                let m = Arc::clone(&m1);
                Box::pin(async move {
                    m.on_delta(&sid, &delta).await;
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

        mgr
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
        if worker.steps.len() > 15 {
            let drain_count = worker.steps.len() - 15;
            worker.steps.drain(0..drain_count);
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        self.state.upsert_task(BackgroundTaskRecord {
            task_id: worker.task_id.clone(),
            title: worker.title.clone(),
            status: worker.status.clone(),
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

    async fn emit_notification(
        &self,
        task_id: &str,
        title: &str,
        status: &str,
        summary: &str,
        audio_target: ResponseAudioTarget,
    ) {
        let (targeted, legacy) = {
            let g = self.inner.lock().await;
            (g.on_notify_targeted.clone(), g.on_notify.clone())
        };
        if let Some(f) = targeted {
            f(task_id, title, status, summary, audio_target);
        } else if let Some(f) = legacy {
            f(task_id, title, status, summary);
        }
    }

    pub async fn spawn(
        self: &Arc<Self>,
        title: &str,
        prompt: &str,
        cwd: Option<String>,
    ) -> Value {
        self.spawn_with_target(title, prompt, cwd, ResponseAudioTarget::Station)
            .await
    }

    pub async fn spawn_with_target(
        self: &Arc<Self>,
        title: &str,
        prompt: &str,
        cwd: Option<String>,
        audio_target: ResponseAudioTarget,
    ) -> Value {
        let task_id = format!("worker_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let clean_title = if title.trim().is_empty() {
            task_id.clone()
        } else {
            title.trim().to_string()
        };
        let now = iso_utc(None);
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut worker = WorkerRuntime {
            task_id: task_id.clone(),
            title: clean_title.clone(),
            prompt: prompt.to_string(),
            cwd,
            audio_target,
            session_id: None,
            turn_id: None,
            status: "running".to_string(),
            output_chunks: Vec::new(),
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
            last_db_sync_at: None,
        };
        self.sync_store(&mut worker);
        self.emit_task_transcript(&task_id, &clean_title, "running", None, None, false);

        let status = worker.status.clone();
        {
            let mut g = self.inner.lock().await;
            g.workers.insert(task_id.clone(), worker);
            let this = Arc::clone(self);
            let tid = task_id.clone();
            let handle = tokio::spawn(async move {
                this.launch_worker(&tid).await;
            });
            g.spawn_tasks.insert(task_id.clone(), handle);
        }

        json!({
            "ok": true,
            "task_id": task_id,
            "title": clean_title,
            "status": status,
        })
    }

    async fn launch_worker(&self, task_id: &str) {
        let (title, prompt, cwd) = {
            let g = self.inner.lock().await;
            let Some(w) = g.workers.get(task_id) else {
                return;
            };
            (w.title.clone(), w.prompt.clone(), w.cwd.clone())
        };

        let session_res = self
            .opencode
            .create_session_with_agent(
                WORKER_INSTRUCTIONS,
                cwd.as_deref(),
                Some(&title),
                Some(AGENT_WORKER),
            )
            .await;

        let session_id = match session_res {
            Ok(sid) => sid,
            Err(err) => {
                self.mark_launch_failed(task_id, &err.to_string()).await;
                return;
            }
        };

        {
            let mut g = self.inner.lock().await;
            let Some(w) = g.workers.get_mut(task_id) else {
                return;
            };
            if w.status == "cancelled" {
                g.spawn_tasks.remove(task_id);
                return;
            }
            w.session_id = Some(session_id.clone());
            w.progress = "Выполняется в фоне".to_string();
            self.sync_store(w);
            g.session_to_task
                .insert(session_id.clone(), task_id.to_string());
        }

        let opts = PromptOptions {
            delivery: PromptDelivery::Queue,
            model: None,
            system: Some(WORKER_INSTRUCTIONS.to_string()),
            ..Default::default()
        };
        match self.opencode.send_prompt(&session_id, &prompt, opts).await {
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
        let notify_args = {
            let mut g = self.inner.lock().await;
            g.spawn_tasks.remove(task_id);
            let Some(w) = g.workers.get_mut(task_id) else {
                return;
            };
            w.status = "failed".to_string();
            w.finished_at_ms = Some(chrono::Utc::now().timestamp_millis());
            w.error = Some(err_msg.to_string());
            w.progress = "Ошибка запуска".to_string();
            w.current_step = Some("Ошибка запуска".to_string());
            w.approval_id = None;
            w.summary = format!("Не удалось запустить задачу: {err_msg}");
            self.sync_store(w);
            (
                w.task_id.clone(),
                w.title.clone(),
                w.summary.clone(),
                w.audio_target,
            )
        };
        self.emit_task_transcript(
            &notify_args.0,
            &notify_args.1,
            "failed",
            Some(&notify_args.2),
            None,
            false,
        );
        self.emit_notification(
            &notify_args.0,
            &notify_args.1,
            "failed",
            &notify_args.2,
            notify_args.3,
        )
        .await;
    }

    pub fn list_tasks(&self, include_completed: bool) -> Vec<BackgroundTaskRecord> {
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
                    .take(STATUS_MAX_STEPS)
                    .rev()
                    .cloned()
                    .collect();
                rec.output_tail = (!w.output_tail.is_empty())
                    .then(|| tail_utf8_bytes(&w.output_tail, STATUS_OUTPUT_TAIL_BYTES));
                rec.elapsed_sec = Some(w.elapsed_sec(now_ms));
            } else {
                if rec.steps.len() > STATUS_MAX_STEPS {
                    let keep_from = rec.steps.len() - STATUS_MAX_STEPS;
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
                .replace("[ACTIVE_TASKS]", "(ACTIVE_TASKS)");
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
            lines.push(format!(
                "- {} | {} | status={} | step={} | elapsed={}s",
                t.task_id, title, t.status, step, t.elapsed_sec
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
        let (session_id, title, summary, audio_target, reasoning) = {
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
            w.status = "cancelled".to_string();
            w.finished_at_ms = Some(chrono::Utc::now().timestamp_millis());
            w.progress = "Отменено".to_string();
            w.current_step = Some("Отменено".to_string());
            w.approval_id = None;
            w.summary = "Задача отменена пользователем.".to_string();
            self.sync_store(w);
            let out = (
                w.session_id.clone(),
                w.title.clone(),
                w.summary.clone(),
                w.audio_target,
                w.clean_reasoning_summary(),
            );
            if let Some(h) = g.spawn_tasks.remove(task_id) {
                h.abort();
            }
            out
        };

        if let Some(sid) = session_id {
            if self.opencode.is_connected() {
                if let Err(err) = self.opencode.interrupt_session(&sid).await {
                    warn!("Failed to interrupt worker session {sid}: {err}");
                }
            }
        }

        self.emit_task_transcript(
            task_id,
            &title,
            "cancelled",
            Some(&summary),
            reasoning.as_deref(),
            false,
        );
        self.emit_notification(task_id, &title, "cancelled", &summary, audio_target)
            .await;
        json!({ "ok": true, "task_id": task_id, "status": "cancelled" })
    }

    pub async fn mark_waiting_approval(
        &self,
        session_id: &str,
        action: &str,
        approval_id: Option<&str>,
    ) -> bool {
        let notify_info = {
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
                status: ThinkingStepStatus::Running,
                started_at: unix_ms_now(),
                finished_at: None,
                duration_ms: None,
            });
            self.sync_store(w);
            (w.task_id.clone(), w.title.clone(), w.audio_target)
        };
        let msg = format!("Нужно подтверждение: {action}");
        self.emit_task_transcript(
            &notify_info.0,
            &notify_info.1,
            "waiting_approval",
            Some(&msg),
            None,
            false,
        );
        self.emit_notification(
            &notify_info.0,
            &notify_info.1,
            "waiting_approval",
            &msg,
            notify_info.2,
        )
        .await;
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
        if info.kind == ThinkingStepKind::Reasoning {
            w.separate_reasoning_block();
            w.reasoning_step_has_delta = false;
        }
        w.current_step = Some(match info.kind {
            ThinkingStepKind::Reasoning => "Обдумывает...".to_string(),
            ThinkingStepKind::Tool => format!("MCP: {}", info.label),
            ThinkingStepKind::Command => format!(
                "Команда: {}",
                info.detail.as_deref().unwrap_or(&info.label)
            ),
            ThinkingStepKind::Approval => "Ожидает подтверждения".to_string(),
        });
        let step_id = if info.item_id.is_empty() {
            format!("step-{}", w.steps.len() + 1)
        } else {
            info.item_id
        };
        if !w.steps.iter().any(|s| s.id == step_id) {
            w.steps.push(ThinkingStep {
                id: step_id,
                kind: info.kind,
                label: info.label,
                detail: info.detail,
                status: ThinkingStepStatus::Running,
                started_at: unix_ms_now(),
                finished_at: None,
                duration_ms: None,
            });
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
        let is_failed = summary.starts_with("failed");
        complete_thinking_step(&mut w.steps, name, summary, is_failed);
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

    async fn on_delta(&self, session_id: &str, delta: &str) {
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
        let notify_args = {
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
                w.progress = "Готово".to_string();
                w.current_step = None;
                let full_text = w.output_chunks.concat();
                let trimmed = full_text.trim();
                w.summary = if trimmed.is_empty() {
                    DEFAULT_COMPLETED_SUMMARY.to_string()
                } else {
                    trimmed.chars().take(240).collect()
                };
            }
            self.sync_store(w);
            (
                w.task_id.clone(),
                w.title.clone(),
                w.status.clone(),
                w.summary.clone(),
                w.audio_target,
                w.is_media_playback,
                w.clean_reasoning_summary(),
            )
        };
        let consolidate_eligible = is_consolidate_eligible_task_event(
            &notify_args.2,
            notify_args.5,
            Some(&notify_args.3),
        );
        self.emit_task_transcript(
            &notify_args.0,
            &notify_args.1,
            &notify_args.2,
            Some(&notify_args.3),
            notify_args.6.as_deref(),
            consolidate_eligible,
        );
        if notify_args.2 == "completed"
            && notify_args.5
            && self.state.is_station_media_audible()
        {
            info!(
                task_id = %notify_args.0,
                title = %notify_args.1,
                "Suppressing spoken completion notification for media worker because Station 2 media playback is active"
            );
            return;
        }
        self.emit_notification(
            &notify_args.0,
            &notify_args.1,
            &notify_args.2,
            &notify_args.3,
            notify_args.4,
        )
        .await;
    }

    async fn on_opencode_disconnected(&self, reason: &str) {
        let failed_notifications: Vec<(String, String, String, ResponseAudioTarget, Option<String>)> = {
            let mut g = self.inner.lock().await;
            for (_, h) in g.spawn_tasks.drain() {
                h.abort();
            }
            let mut out = Vec::new();
            for w in g.workers.values_mut() {
                if w.status == "running" || w.status == "waiting_approval" {
                    w.status = "failed".to_string();
                    w.finished_at_ms = Some(chrono::Utc::now().timestamp_millis());
                    w.approval_id = None;
                    w.error = Some(reason.to_string());
                    w.progress = "Соединение с OpenCode потеряно".to_string();
                    w.current_step = Some("Соединение с OpenCode потеряно".to_string());
                    w.summary = format!("Ошибка: {reason}");
                    self.sync_store(w);
                    out.push((
                        w.task_id.clone(),
                        w.title.clone(),
                        w.summary.clone(),
                        w.audio_target,
                        w.clean_reasoning_summary(),
                    ));
                }
            }
            out
        };
        for (task_id, title, summary, audio_target, reasoning) in failed_notifications {
            self.emit_task_transcript(
                &task_id,
                &title,
                "failed",
                Some(&summary),
                reasoning.as_deref(),
                false,
            );
            self.emit_notification(&task_id, &title, "failed", &summary, audio_target)
                .await;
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
        mgr.on_delta("ses-db-1", "Отчёт готов.").await;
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
                "Открой YouTube Music через playwright-cli и вызови media_play_browser_audio(action=\"start\")",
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
        mgr.on_delta("ses-r1", "Найдено 2 устаревших параметра в конфиге.")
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
        mgr.on_delta("ses-r2", "Запустил Daft Punk в браузере.").await;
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
}
