use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::debug;

use crate::dialogue::fsm::{FsmState, ResponseAudioTarget};
use crate::opencode::task_manager::TaskCompletionPayload;
use crate::state::ThinkingStep;

pub type SpeakFuture = Pin<Box<dyn Future<Output = bool> + Send>>;
pub type SpeakFn = Arc<dyn Fn(String) -> SpeakFuture + Send + Sync>;
pub type TargetedSpeakFn = Arc<dyn Fn(String, ResponseAudioTarget) -> SpeakFuture + Send + Sync>;
pub type BatchDeliverFn =
    Arc<dyn Fn(Vec<PendingNotification>, ResponseAudioTarget) -> SpeakFuture + Send + Sync>;
pub type ActiveSiblingsFn = Arc<dyn Fn() -> bool + Send + Sync>;
pub type DeliveryReadyFn = Arc<dyn Fn() -> bool + Send + Sync>;
pub type FsmStateGetter = Arc<dyn Fn() -> FsmState + Send + Sync>;
pub type IdleSinceGetter = Arc<dyn Fn() -> Instant + Send + Sync>;

const MULTI_COALESCE_CAP: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
pub struct PendingNotification {
    pub task_id: String,
    pub title: String,
    pub status: String,
    pub summary: String,
    pub priority: u8, // 0 = urgent (failed / waiting_approval / ask_user), 1 = normal
    pub enqueued_at: Instant,
    pub audio_target: ResponseAudioTarget,
    pub ask_user: bool,
    pub is_media_playback: bool,
    pub approval_id: Option<String>,
    pub approval_action: Option<String>,
    pub steps: Vec<ThinkingStep>,
    pub reasoning_summary: Option<String>,
    pub duration_ms: Option<f64>,
    pub source: String,
}

struct QueueState {
    items: HashMap<String, PendingNotification>,
    batch_started_at: Option<Instant>,
    idle_silence: Duration,
    coalesce_window: Duration,
}

pub struct GentleNotificationQueue {
    get_fsm_state: FsmStateGetter,
    get_idle_since: IdleSinceGetter,
    speak_fn: TargetedSpeakFn,
    batch_deliver_fn: Option<BatchDeliverFn>,
    has_active_siblings: Option<ActiveSiblingsFn>,
    can_deliver_fsm: Option<DeliveryReadyFn>,
    max_queue_size: usize,
    poll_interval: Duration,
    inner: Arc<Mutex<QueueState>>,
    stop_flag: Arc<AtomicBool>,
    wake_notify: Arc<Notify>,
    worker: tokio::sync::Mutex<Option<JoinHandle<()>>>,
}

impl GentleNotificationQueue {
    pub fn new(
        get_fsm_state: FsmStateGetter,
        get_idle_since: IdleSinceGetter,
        speak_fn: SpeakFn,
        idle_silence_sec: f64,
        coalesce_window_sec: f64,
        max_queue_size: usize,
    ) -> Self {
        let targeted: TargetedSpeakFn = Arc::new(move |phrase, _target| (speak_fn)(phrase));
        Self::new_with_target(
            get_fsm_state,
            get_idle_since,
            targeted,
            idle_silence_sec,
            coalesce_window_sec,
            max_queue_size,
        )
    }

    pub fn new_with_target(
        get_fsm_state: FsmStateGetter,
        get_idle_since: IdleSinceGetter,
        speak_fn: TargetedSpeakFn,
        idle_silence_sec: f64,
        coalesce_window_sec: f64,
        max_queue_size: usize,
    ) -> Self {
        Self {
            get_fsm_state,
            get_idle_since,
            speak_fn,
            batch_deliver_fn: None,
            has_active_siblings: None,
            can_deliver_fsm: None,
            max_queue_size: max_queue_size.max(1),
            poll_interval: Duration::from_millis(250),
            inner: Arc::new(Mutex::new(QueueState {
                items: HashMap::new(),
                batch_started_at: None,
                idle_silence: Duration::from_secs_f64(idle_silence_sec.max(0.0)),
                coalesce_window: Duration::from_secs_f64(coalesce_window_sec.max(0.0)),
            })),
            stop_flag: Arc::new(AtomicBool::new(false)),
            wake_notify: Arc::new(Notify::new()),
            worker: tokio::sync::Mutex::new(None),
        }
    }

    pub fn with_batch_deliver(mut self, cb: BatchDeliverFn) -> Self {
        self.batch_deliver_fn = Some(cb);
        self
    }

    pub fn with_active_siblings(mut self, check: ActiveSiblingsFn) -> Self {
        self.has_active_siblings = Some(check);
        self
    }

    pub fn with_delivery_ready(mut self, check: DeliveryReadyFn) -> Self {
        self.can_deliver_fsm = Some(check);
        self
    }

    fn is_fsm_ready_for_delivery(&self) -> bool {
        match &self.can_deliver_fsm {
            Some(check) => check(),
            None => (self.get_fsm_state)() == FsmState::Idle,
        }
    }

    pub fn set_timings(&self, idle_silence_sec: f64, coalesce_window_sec: f64) {
        if let Ok(mut g) = self.inner.lock() {
            if idle_silence_sec.is_finite() {
                g.idle_silence = Duration::from_secs_f64(idle_silence_sec.max(0.0));
            }
            if coalesce_window_sec.is_finite() {
                g.coalesce_window = Duration::from_secs_f64(coalesce_window_sec.max(0.0));
            }
        }
        self.wake_notify.notify_one();
    }

    pub fn timings(&self) -> (Duration, Duration) {
        let g = self.inner.lock().unwrap();
        (g.idle_silence, g.coalesce_window)
    }

    pub fn pending_count(&self) -> usize {
        self.inner.lock().unwrap().items.len()
    }

    pub async fn start(self: &Arc<Self>) {
        let mut guard = self.worker.lock().await;
        if guard.is_some() {
            return;
        }
        self.stop_flag.store(false, Ordering::SeqCst);
        let this = Arc::clone(self);
        *guard = Some(tokio::spawn(async move {
            this.run_loop().await;
        }));
    }

    pub async fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.wake_notify.notify_waiters();
        if let Some(handle) = self.worker.lock().await.take() {
            handle.abort();
            let _ = handle.await;
        }
    }

    pub fn enqueue(&self, task_id: &str, title: &str, status: &str, summary: &str) {
        self.enqueue_with_target(task_id, title, status, summary, ResponseAudioTarget::Station);
    }

    pub fn enqueue_with_target(
        &self,
        task_id: &str,
        title: &str,
        status: &str,
        summary: &str,
        audio_target: ResponseAudioTarget,
    ) {
        let now = Instant::now();
        let priority = if status == "failed" || status == "waiting_approval" {
            0
        } else {
            1
        };
        let item = PendingNotification {
            task_id: task_id.to_string(),
            title: title.to_string(),
            status: status.to_string(),
            summary: summary.to_string(),
            priority,
            enqueued_at: now,
            audio_target,
            ask_user: false,
            is_media_playback: false,
            approval_id: None,
            approval_action: None,
            steps: Vec::new(),
            reasoning_summary: None,
            duration_ms: None,
            source: "generic".to_string(),
        };
        self.enqueue_item(item);
    }

    pub fn enqueue_completion(&self, payload: TaskCompletionPayload) {
        let now = Instant::now();
        let priority = if payload.status == "failed"
            || payload.status == "waiting_approval"
            || payload.ask_user
        {
            0
        } else {
            1
        };
        let item = PendingNotification {
            task_id: payload.task_id,
            title: payload.title,
            status: payload.status,
            summary: payload.summary,
            priority,
            enqueued_at: now,
            audio_target: payload.audio_target,
            ask_user: payload.ask_user,
            is_media_playback: payload.is_media_playback,
            approval_id: payload.approval_id,
            approval_action: payload.approval_action,
            steps: payload.steps,
            reasoning_summary: payload.reasoning_summary,
            duration_ms: payload.duration_ms,
            source: "worker".to_string(),
        };
        self.enqueue_item(item);
    }

    fn enqueue_item(&self, item: PendingNotification) {
        let now = item.enqueued_at;
        let task_id = item.task_id.clone();
        let priority = item.priority;
        {
            let mut g = self.inner.lock().unwrap();
            if g.items.contains_key(&task_id) {
                g.items.insert(task_id, item);
            } else {
                if g.items.len() >= self.max_queue_size
                    && !Self::evict_lowest_priority_oldest(&mut g.items, priority)
                {
                    debug!("Dropping normal notification '{task_id}': queue full of urgent items.");
                    return;
                }
                g.items.insert(task_id, item);
                if g.batch_started_at.is_none() {
                    g.batch_started_at = Some(now);
                }
            }
        }
        self.wake_notify.notify_one();
    }

    fn evict_lowest_priority_oldest(
        items: &mut HashMap<String, PendingNotification>,
        incoming_priority: u8,
    ) -> bool {
        let victim = items
            .values()
            .max_by(|a, b| {
                a.priority
                    .cmp(&b.priority)
                    .then_with(|| b.enqueued_at.cmp(&a.enqueued_at))
            })
            .cloned();
        let Some(v) = victim else {
            return false;
        };
        if v.priority < incoming_priority {
            return false;
        }
        items.remove(&v.task_id);
        true
    }

    fn can_deliver_now(&self, g: &QueueState, now: Instant) -> bool {
        if g.items.is_empty() {
            return false;
        }
        if !self.is_fsm_ready_for_delivery() {
            return false;
        }
        let idle_since = (self.get_idle_since)();
        if now.saturating_duration_since(idle_since) < g.idle_silence {
            return false;
        }
        if g.items.values().any(|item| item.priority == 0) {
            return true;
        }
        let siblings_running = self
            .has_active_siblings
            .as_ref()
            .is_some_and(|check| check());
        // Single normal completion with no running sibling tasks delivers immediately once
        // DialogueFsm is idle past the quiet grace window — avoiding the 12 s stall.
        if g.items.len() == 1 && !siblings_running {
            return true;
        }
        let started = g.batch_started_at.unwrap_or(now);
        let effective_coalesce = g.coalesce_window.min(MULTI_COALESCE_CAP);
        now.saturating_duration_since(started) >= effective_coalesce
    }

    pub fn pop_ready_batch(&self, now_override: Option<Instant>) -> Vec<PendingNotification> {
        let now = now_override.unwrap_or_else(Instant::now);
        let mut g = self.inner.lock().unwrap();
        if !self.can_deliver_now(&g, now) {
            return Vec::new();
        }
        let mut batch: Vec<PendingNotification> = g.items.drain().map(|(_, v)| v).collect();
        batch.sort_by(|a, b| {
            a.priority
                .cmp(&b.priority)
                .then_with(|| a.enqueued_at.cmp(&b.enqueued_at))
        });
        g.batch_started_at = None;
        batch
    }

    pub fn format_batch_phrase(batch: &[PendingNotification]) -> String {
        if batch.is_empty() {
            return String::new();
        }
        if batch.len() == 1 {
            let n = &batch[0];
            return match n.status.as_str() {
                "failed" => format!("Фоновая задача «{}» завершилась с ошибкой.", n.title),
                "waiting_approval" => {
                    format!("Фоновая задача «{}» ждёт вашего подтверждения.", n.title)
                }
                "cancelled" => format!("Фоновая задача «{}» отменена.", n.title),
                _ => format!("Фоновая задача «{}» готова.", n.title),
            };
        }

        let urgent: Vec<&PendingNotification> = batch.iter().filter(|n| n.priority == 0).collect();
        let normal: Vec<&PendingNotification> = batch.iter().filter(|n| n.priority > 0).collect();
        let mut parts: Vec<String> = Vec::new();

        if !urgent.is_empty() {
            let titles = urgent
                .iter()
                .take(2)
                .map(|n| format!("«{}»", n.title))
                .collect::<Vec<_>>()
                .join(", ");
            let extra = if urgent.len() > 2 {
                format!(" и ещё {}", urgent.len() - 2)
            } else {
                String::new()
            };
            parts.push(format!("Требуют внимания задачи: {titles}{extra}"));
        }
        if !normal.is_empty() {
            if normal.len() == 1 {
                parts.push(format!("Готова задача «{}»", normal[0].title));
            } else {
                let titles = normal
                    .iter()
                    .take(3)
                    .map(|n| format!("«{}»", n.title))
                    .collect::<Vec<_>>()
                    .join(", ");
                let extra = if normal.len() > 3 {
                    format!(" и ещё {}", normal.len() - 3)
                } else {
                    String::new()
                };
                parts.push(format!(
                    "Завершены {} фоновые задачи: {titles}{extra}",
                    normal.len()
                ));
            }
        }
        format!("{}.", parts.join(". "))
    }

    fn pop_next_delivery_unit(
        &self,
    ) -> Option<(Vec<PendingNotification>, ResponseAudioTarget, Option<Instant>)> {
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        if !self.can_deliver_now(&g, now) {
            return None;
        }
        let mut sorted: Vec<&PendingNotification> = g.items.values().collect();
        sorted.sort_by(|a, b| {
            a.priority
                .cmp(&b.priority)
                .then_with(|| a.enqueued_at.cmp(&b.enqueued_at))
        });

        // Deliver one unit per tick so approvals, [ASK_USER] questions, and distinct audio
        // targets never crowd out or drop sibling items when FSM leaves Idle.
        let (selected_ids, target) =
            if let Some(appr) = sorted.iter().find(|n| n.status == "waiting_approval") {
                (vec![appr.task_id.clone()], appr.audio_target)
            } else if let Some(ask) = sorted.iter().find(|n| n.ask_user) {
                (vec![ask.task_id.clone()], ask.audio_target)
            } else {
                let first_target = sorted[0].audio_target;
                let ids = sorted
                    .iter()
                    .filter(|n| {
                        n.audio_target == first_target
                            && n.status != "waiting_approval"
                            && !n.ask_user
                    })
                    .map(|n| n.task_id.clone())
                    .collect();
                (ids, first_target)
            };

        let prev_batch_started = g.batch_started_at;
        let mut unit = Vec::with_capacity(selected_ids.len());
        for tid in selected_ids {
            if let Some(item) = g.items.remove(&tid) {
                unit.push(item);
            }
        }
        g.batch_started_at = g.items.values().map(|i| i.enqueued_at).min();
        if unit.is_empty() {
            return None;
        }
        Some((unit, target, prev_batch_started))
    }

    fn requeue_items(&self, items: Vec<PendingNotification>, prev_batch_started: Option<Instant>) {
        if items.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        let mut earliest = items.iter().map(|i| i.enqueued_at).min();
        if let Some(prev) = prev_batch_started {
            earliest = Some(match earliest {
                Some(e) => e.min(prev),
                None => prev,
            });
        }
        for item in items {
            g.items.entry(item.task_id.clone()).or_insert(item);
        }
        if let Some(e) = earliest {
            g.batch_started_at = Some(match g.batch_started_at {
                Some(cur) => cur.min(e),
                None => e,
            });
        }
    }

    pub async fn flush_if_ready(&self) -> bool {
        let Some((unit, target, prev_batch_started)) = self.pop_next_delivery_unit() else {
            return false;
        };
        if !self.is_fsm_ready_for_delivery() {
            self.requeue_items(unit, prev_batch_started);
            return false;
        }
        let delivered = if let Some(ref deliver) = self.batch_deliver_fn {
            deliver(unit.clone(), target).await
        } else {
            let phrase = Self::format_batch_phrase(&unit);
            if !phrase.is_empty() {
                // Legacy speak_fn records transcript before speaking and returns false when
                // audio is intentionally suppressed (e.g. Web Chat / disconnected WebLive).
                let _ = (self.speak_fn)(phrase, target).await;
            }
            true
        };
        if !delivered {
            self.requeue_items(unit, prev_batch_started);
            return false;
        }
        if self.pending_count() > 0 {
            self.wake_notify.notify_one();
        }
        true
    }

    async fn run_loop(&self) {
        while !self.stop_flag.load(Ordering::SeqCst) {
            let _ = self.flush_if_ready().await;
            tokio::select! {
                _ = self.wake_notify.notified() => {}
                _ = tokio::time::sleep(self.poll_interval) => {}
            }
        }
    }
}
