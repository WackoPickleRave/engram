use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::warn;
use uuid::Uuid;

use crate::codex::rpc_client::{describe_started_item, CodexRpcClient};
use crate::dialogue::fsm::ResponseAudioTarget;
use crate::state::{
    complete_thinking_step, iso_utc, tail_utf8_bytes, truncate_utf8_bytes, unix_ms_now,
    BackgroundTaskRecord, StateStore, TaskEventRef, ThinkingStep, ThinkingStepKind,
    ThinkingStepStatus, TranscriptKind,
};

pub const WORKER_INSTRUCTIONS: &str = "Ты фоновый агент ENGRAM. Выполняй задачу автономно и аккуратно. \
    В конце сформируй короткое резюме результата (1-2 предложения по-русски) \
    для мягкого голосового уведомления владельца.";

pub type NotifyCallback = Arc<dyn Fn(&str, &str, &str, &str) + Send + Sync>;
pub type TargetedNotifyCallback =
    Arc<dyn Fn(&str, &str, &str, &str, ResponseAudioTarget) + Send + Sync>;

#[derive(Clone)]
struct WorkerRuntime {
    task_id: String,
    title: String,
    prompt: String,
    cwd: Option<String>,
    audio_target: ResponseAudioTarget,
    thread_id: Option<String>,
    turn_id: Option<String>,
    status: String,
    output_chunks: Vec<String>,
    progress: String,
    summary: String,
    error: Option<String>,
    current_step: Option<String>,
    reasoning_preview: String,
    steps: Vec<ThinkingStep>,
    output_tail: String,
    approval_id: Option<String>,
    created_at: String,
    updated_at: String,
}

struct TaskManagerInner {
    workers: HashMap<String, WorkerRuntime>,
    thread_to_task: HashMap<String, String>,
    spawn_tasks: HashMap<String, JoinHandle<()>>,
    on_notify: Option<NotifyCallback>,
    on_notify_targeted: Option<TargetedNotifyCallback>,
}

pub struct BackgroundTaskManager {
    codex: Arc<CodexRpcClient>,
    state: StateStore,
    inner: Arc<Mutex<TaskManagerInner>>,
}

impl BackgroundTaskManager {
    pub async fn new(
        codex: Arc<CodexRpcClient>,
        state: StateStore,
        on_notify: Option<NotifyCallback>,
    ) -> Arc<Self> {
        let mgr = Arc::new(Self {
            codex: Arc::clone(&codex),
            state,
            inner: Arc::new(Mutex::new(TaskManagerInner {
                workers: HashMap::new(),
                thread_to_task: HashMap::new(),
                spawn_tasks: HashMap::new(),
                on_notify,
                on_notify_targeted: None,
            })),
        });

        let m1 = Arc::clone(&mgr);
        codex
            .on_agent_delta(Arc::new(move |tid, _turn_id, delta| {
                let m = Arc::clone(&m1);
                Box::pin(async move {
                    m.on_delta(&tid, &delta).await;
                })
            }))
            .await;

        let m2 = Arc::clone(&mgr);
        codex
            .on_tool_progress(Arc::new(move |tid, _turn_id, label| {
                let m = Arc::clone(&m2);
                Box::pin(async move {
                    m.on_tool_progress(&tid, &label).await;
                })
            }))
            .await;

        let m3 = Arc::clone(&mgr);
        codex
            .on_turn_completed(Arc::new(move |tid, _turn_id, params| {
                let m = Arc::clone(&m3);
                Box::pin(async move {
                    m.on_turn_completed(&tid, &params).await;
                })
            }))
            .await;

        let m4 = Arc::clone(&mgr);
        codex
            .on_disconnected(Arc::new(move |reason| {
                let m = Arc::clone(&m4);
                Box::pin(async move {
                    m.on_codex_disconnected(&reason).await;
                })
            }))
            .await;

        let m5 = Arc::clone(&mgr);
        codex
            .on_item_started(Arc::new(move |tid, _turn_id, item| {
                let m = Arc::clone(&m5);
                Box::pin(async move {
                    m.on_item_started(&tid, &item).await;
                })
            }))
            .await;

        let m6 = Arc::clone(&mgr);
        codex
            .on_reasoning_delta(Arc::new(move |tid, _turn_id, delta| {
                let m = Arc::clone(&m6);
                Box::pin(async move {
                    m.on_reasoning_delta(&tid, &delta).await;
                })
            }))
            .await;

        let m7 = Arc::clone(&mgr);
        codex
            .on_reasoning_completed(Arc::new(move |tid, _turn_id, summary| {
                let m = Arc::clone(&m7);
                Box::pin(async move {
                    m.on_reasoning_completed(&tid, &summary).await;
                })
            }))
            .await;

        let m8 = Arc::clone(&mgr);
        codex
            .on_tool_completed(Arc::new(move |tid, _turn_id, name, summary| {
                let m = Arc::clone(&m8);
                Box::pin(async move {
                    m.on_tool_completed(&tid, &name, &summary).await;
                })
            }))
            .await;

        let m9 = Arc::clone(&mgr);
        codex
            .on_command_output_delta(Arc::new(move |tid, _turn_id, delta| {
                let m = Arc::clone(&m9);
                Box::pin(async move {
                    m.on_command_output_delta(&tid, &delta).await;
                })
            }))
            .await;

        mgr
    }

    fn sync_store(&self, worker: &mut WorkerRuntime) {
        worker.updated_at = iso_utc(None);
        if worker.reasoning_preview.len() > 600 {
            worker.reasoning_preview = tail_utf8_bytes(&worker.reasoning_preview, 600);
        }
        if worker.output_tail.len() > 1500 {
            worker.output_tail = tail_utf8_bytes(&worker.output_tail, 1500);
        }
        if worker.steps.len() > 15 {
            let drain_count = worker.steps.len() - 15;
            worker.steps.drain(0..drain_count);
        }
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
            reasoning_preview: if worker.reasoning_preview.is_empty() {
                None
            } else {
                Some(truncate_utf8_bytes(&worker.reasoning_preview, 600))
            },
            steps: worker.steps.clone(),
            output_tail: if worker.output_tail.is_empty() {
                None
            } else {
                Some(worker.output_tail.clone())
            },
            approval_id: worker.approval_id.clone(),
        });
    }

    fn emit_task_transcript(&self, task_id: &str, title: &str, status: &str, summary: Option<&str>) {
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
            .map(|s| truncate_utf8_bytes(s, 300));
        self.state.add_event_transcript(
            TranscriptKind::TaskEvent,
            label,
            TaskEventRef {
                task_id: task_id.to_string(),
                source: "codex_task".to_string(),
                title: title.to_string(),
                status: status.to_string(),
                summary: clean_summary,
            },
        );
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
        let mut worker = WorkerRuntime {
            task_id: task_id.clone(),
            title: clean_title.clone(),
            prompt: prompt.to_string(),
            cwd,
            audio_target,
            thread_id: None,
            turn_id: None,
            status: "running".to_string(),
            output_chunks: Vec::new(),
            progress: "Запуск...".to_string(),
            summary: String::new(),
            error: None,
            current_step: Some("Запуск...".to_string()),
            reasoning_preview: String::new(),
            steps: Vec::new(),
            output_tail: String::new(),
            approval_id: None,
            created_at: now.clone(),
            updated_at: now,
        };
        self.sync_store(&mut worker);
        self.emit_task_transcript(&task_id, &clean_title, "running", None);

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
        let (prompt, cwd) = {
            let g = self.inner.lock().await;
            let Some(w) = g.workers.get(task_id) else {
                return;
            };
            (w.prompt.clone(), w.cwd.clone())
        };

        let codex_cfg = self.codex.config();
        let working_model = (!codex_cfg.working_model.trim().is_empty())
            .then_some(codex_cfg.working_model.as_str());
        let thread_res = self
            .codex
            .start_thread_with_options(
                WORKER_INSTRUCTIONS,
                cwd.as_deref(),
                Some(json!({ "role": "background_worker", "task_id": task_id })),
                working_model,
                None,
            )
            .await;

        let thread_id = match thread_res {
            Ok(tid) => tid,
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
            w.thread_id = Some(thread_id.clone());
            w.progress = "Выполняется в фоне".to_string();
            self.sync_store(w);
            g.thread_to_task
                .insert(thread_id.clone(), task_id.to_string());
        }

        match self
            .codex
            .start_turn_with_options(&thread_id, &prompt, None, working_model, None)
            .await
        {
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
        self.emit_task_transcript(&notify_args.0, &notify_args.1, "failed", Some(&notify_args.2));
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
        self.state.list_tasks(include_completed)
    }

    pub async fn get_status(&self, task_id: &str) -> Value {
        let g = self.inner.lock().await;
        let Some(w) = g.workers.get(task_id) else {
            return json!({ "ok": false, "error": "task_not_found", "task_id": task_id });
        };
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
        json!({
            "ok": true,
            "task_id": w.task_id,
            "title": w.title,
            "status": w.status,
            "progress": w.progress,
            "summary": summary,
            "error": w.error,
            "created_at": w.created_at,
            "updated_at": w.updated_at,
        })
    }

    pub async fn steer(&self, task_id: &str, instruction: &str) -> Value {
        let (thread_id, turn_id) = {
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
            let Some(tid) = w.thread_id.clone() else {
                return json!({
                    "ok": false,
                    "error": "Task thread is still initializing",
                    "task_id": task_id,
                });
            };
            (tid, w.turn_id.clone())
        };

        if let Err(err) = self
            .codex
            .steer_turn(&thread_id, instruction, turn_id.as_deref())
            .await
        {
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
        let (thread_id, turn_id, title, summary, audio_target) = {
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
            w.progress = "Отменено".to_string();
            w.current_step = Some("Отменено".to_string());
            w.approval_id = None;
            w.summary = "Задача отменена пользователем.".to_string();
            self.sync_store(w);
            let out = (
                w.thread_id.clone(),
                w.turn_id.clone(),
                w.title.clone(),
                w.summary.clone(),
                w.audio_target,
            );
            if let Some(h) = g.spawn_tasks.remove(task_id) {
                h.abort();
            }
            out
        };

        if let Some(tid) = thread_id {
            if self.codex.is_connected() {
                if let Err(err) = self.codex.interrupt_turn(&tid, turn_id.as_deref()).await {
                    warn!("Failed to interrupt worker thread {tid}: {err}");
                }
            }
        }

        self.emit_task_transcript(task_id, &title, "cancelled", Some(&summary));
        self.emit_notification(task_id, &title, "cancelled", &summary, audio_target)
            .await;
        json!({ "ok": true, "task_id": task_id, "status": "cancelled" })
    }

    pub async fn mark_waiting_approval(
        &self,
        thread_id: &str,
        action: &str,
        approval_id: Option<&str>,
    ) -> bool {
        let notify_info = {
            let mut g = self.inner.lock().await;
            let Some(task_id) = g.thread_to_task.get(thread_id).cloned() else {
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
        self.emit_task_transcript(&notify_info.0, &notify_info.1, "waiting_approval", Some(&msg));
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

    pub async fn mark_approval_resolved(&self, thread_id: &str, approved: bool) {
        let mut g = self.inner.lock().await;
        let Some(task_id) = g.thread_to_task.get(thread_id).cloned() else {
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

    async fn on_item_started(&self, thread_id: &str, item: &Value) {
        let Some(info) = describe_started_item(item) else {
            return;
        };
        let mut g = self.inner.lock().await;
        let Some(task_id) = g.thread_to_task.get(thread_id).cloned() else {
            return;
        };
        let Some(w) = g.workers.get_mut(&task_id) else {
            return;
        };
        if w.status == "cancelled" {
            return;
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

    async fn on_reasoning_delta(&self, thread_id: &str, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let mut g = self.inner.lock().await;
        let Some(task_id) = g.thread_to_task.get(thread_id).cloned() else {
            return;
        };
        let Some(w) = g.workers.get_mut(&task_id) else {
            return;
        };
        if w.status == "cancelled" {
            return;
        }
        w.reasoning_preview.push_str(delta);
        if w.current_step.is_none() {
            w.current_step = Some("Обдумывает...".to_string());
        }
        self.sync_store(w);
    }

    async fn on_reasoning_completed(&self, thread_id: &str, summary: &str) {
        let mut g = self.inner.lock().await;
        let Some(task_id) = g.thread_to_task.get(thread_id).cloned() else {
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
        if w.reasoning_preview.is_empty() && !summary.trim().is_empty() {
            w.reasoning_preview = summary.trim().to_string();
        }
        self.sync_store(w);
    }

    async fn on_tool_completed(&self, thread_id: &str, name: &str, summary: &str) {
        let mut g = self.inner.lock().await;
        let Some(task_id) = g.thread_to_task.get(thread_id).cloned() else {
            return;
        };
        let Some(w) = g.workers.get_mut(&task_id) else {
            return;
        };
        if w.status == "cancelled" {
            return;
        }
        let is_failed = summary.starts_with("failed");
        complete_thinking_step(&mut w.steps, name, summary, is_failed);
        self.sync_store(w);
    }

    async fn on_command_output_delta(&self, thread_id: &str, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let mut g = self.inner.lock().await;
        let Some(task_id) = g.thread_to_task.get(thread_id).cloned() else {
            return;
        };
        let Some(w) = g.workers.get_mut(&task_id) else {
            return;
        };
        if w.status == "cancelled" {
            return;
        }
        w.output_tail.push_str(delta);
        self.sync_store(w);
    }

    async fn on_delta(&self, thread_id: &str, delta: &str) {
        let mut g = self.inner.lock().await;
        let Some(task_id) = g.thread_to_task.get(thread_id).cloned() else {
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
        self.sync_store(w);
    }

    async fn on_tool_progress(&self, thread_id: &str, label: &str) {
        let mut g = self.inner.lock().await;
        let Some(task_id) = g.thread_to_task.get(thread_id).cloned() else {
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

    async fn on_turn_completed(&self, thread_id: &str, params: &Value) {
        let notify_args = {
            let mut g = self.inner.lock().await;
            let Some(task_id) = g.thread_to_task.get(thread_id).cloned() else {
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
                    "Задача успешно выполнена.".to_string()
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
            )
        };
        self.emit_task_transcript(
            &notify_args.0,
            &notify_args.1,
            &notify_args.2,
            Some(&notify_args.3),
        );
        self.emit_notification(
            &notify_args.0,
            &notify_args.1,
            &notify_args.2,
            &notify_args.3,
            notify_args.4,
        )
        .await;
    }

    async fn on_codex_disconnected(&self, reason: &str) {
        let failed_notifications: Vec<(String, String, String, ResponseAudioTarget)> = {
            let mut g = self.inner.lock().await;
            for (_, h) in g.spawn_tasks.drain() {
                h.abort();
            }
            let mut out = Vec::new();
            for w in g.workers.values_mut() {
                if w.status == "running" || w.status == "waiting_approval" {
                    w.status = "failed".to_string();
                    w.approval_id = None;
                    w.error = Some(reason.to_string());
                    w.progress = "Соединение с Codex потеряно".to_string();
                    w.current_step = Some("Соединение с Codex потеряно".to_string());
                    w.summary = format!("Ошибка: {reason}");
                    self.sync_store(w);
                    out.push((
                        w.task_id.clone(),
                        w.title.clone(),
                        w.summary.clone(),
                        w.audio_target,
                    ));
                }
            }
            out
        };
        for (task_id, title, summary, audio_target) in failed_notifications {
            self.emit_task_transcript(&task_id, &title, "failed", Some(&summary));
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
    use crate::config::CodexConfig;

    #[tokio::test]
    async fn test_task_manager_live_fields_and_cancel() {
        let store = StateStore::new(false);
        let codex = CodexRpcClient::new(CodexConfig::default(), Some(store.clone()), None);
        let mgr = BackgroundTaskManager::new(codex, store.clone(), None).await;

        let spawned = mgr.spawn("Тестовая задача", "Сделай дело", None).await;
        assert_eq!(spawned["ok"], true);
        let task_id = spawned["task_id"].as_str().unwrap().to_string();

        // Simulate thread attachment and live updates
        {
            let mut g = mgr.inner.lock().await;
            g.thread_to_task
                .insert("thr-bg-1".to_string(), task_id.clone());
            if let Some(w) = g.workers.get_mut(&task_id) {
                w.thread_id = Some("thr-bg-1".to_string());
            }
        }

        mgr.on_item_started(
            "thr-bg-1",
            &json!({ "id": "item-1", "type": "mcpToolCall", "server": "obsidian", "tool": "search" }),
        )
        .await;
        mgr.on_reasoning_delta("thr-bg-1", "Анализирую заметки...").await;
        mgr.on_command_output_delta("thr-bg-1", "output line 1\n").await;
        mgr.on_tool_completed("thr-bg-1", "obsidian/search", "completed (3 hits)")
            .await;

        let rec = store.get_task(&task_id).expect("task in store");
        assert_eq!(rec.current_step.as_deref(), Some("MCP: obsidian/search"));
        assert_eq!(rec.reasoning_preview.as_deref(), Some("Анализирую заметки..."));
        assert_eq!(rec.output_tail.as_deref(), Some("output line 1\n"));
        assert_eq!(rec.steps.len(), 1);
        assert_eq!(rec.steps[0].status, ThinkingStepStatus::Completed);

        assert!(
            mgr.mark_waiting_approval("thr-bg-1", "rm -rf /tmp/x", Some("appr-123"))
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
}
