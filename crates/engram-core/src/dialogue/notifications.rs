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

pub type SpeakFuture = Pin<Box<dyn Future<Output = bool> + Send>>;
pub type SpeakFn = Arc<dyn Fn(String) -> SpeakFuture + Send + Sync>;
pub type TargetedSpeakFn = Arc<dyn Fn(String, ResponseAudioTarget) -> SpeakFuture + Send + Sync>;
pub type FsmStateGetter = Arc<dyn Fn() -> FsmState + Send + Sync>;
pub type IdleSinceGetter = Arc<dyn Fn() -> Instant + Send + Sync>;

#[derive(Debug, Clone)]
pub struct PendingNotification {
    pub task_id: String,
    pub title: String,
    pub status: String,
    pub summary: String,
    pub priority: u8, // 0 = urgent (failed / waiting_approval), 1 = normal
    pub enqueued_at: Instant,
    pub audio_target: ResponseAudioTarget,
}

struct QueueState {
    items: HashMap<String, PendingNotification>,
    batch_started_at: Option<Instant>,
}

pub struct GentleNotificationQueue {
    get_fsm_state: FsmStateGetter,
    get_idle_since: IdleSinceGetter,
    speak_fn: TargetedSpeakFn,
    idle_silence: Duration,
    coalesce_window: Duration,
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
            idle_silence: Duration::from_secs_f64(idle_silence_sec.max(0.0)),
            coalesce_window: Duration::from_secs_f64(coalesce_window_sec.max(0.0)),
            max_queue_size: max_queue_size.max(1),
            poll_interval: Duration::from_millis(250),
            inner: Arc::new(Mutex::new(QueueState {
                items: HashMap::new(),
                batch_started_at: None,
            })),
            stop_flag: Arc::new(AtomicBool::new(false)),
            wake_notify: Arc::new(Notify::new()),
            worker: tokio::sync::Mutex::new(None),
        }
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
        };

        {
            let mut g = self.inner.lock().unwrap();
            if g.items.contains_key(task_id) {
                g.items.insert(task_id.to_string(), item);
            } else {
                if g.items.len() >= self.max_queue_size
                    && !Self::evict_lowest_priority_oldest(&mut g.items, priority)
                {
                    debug!("Dropping normal notification '{task_id}': queue full of urgent items.");
                    return;
                }
                g.items.insert(task_id.to_string(), item);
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
        if (self.get_fsm_state)() != FsmState::Idle {
            return false;
        }
        let idle_since = (self.get_idle_since)();
        if now.saturating_duration_since(idle_since) < self.idle_silence {
            return false;
        }
        if g.items.values().any(|item| item.priority == 0) {
            return true;
        }
        let started = g.batch_started_at.unwrap_or(now);
        now.saturating_duration_since(started) >= self.coalesce_window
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

    pub async fn flush_if_ready(&self) -> bool {
        let prev_batch_started = self.inner.lock().unwrap().batch_started_at;
        let batch = self.pop_ready_batch(None);
        if batch.is_empty() {
            return false;
        }
        let phrase = Self::format_batch_phrase(&batch);
        if phrase.is_empty() {
            return false;
        }
        if (self.get_fsm_state)() != FsmState::Idle {
            let mut g = self.inner.lock().unwrap();
            let mut earliest = batch.iter().map(|i| i.enqueued_at).min();
            if let Some(prev) = prev_batch_started {
                earliest = Some(match earliest {
                    Some(e) => e.min(prev),
                    None => prev,
                });
            }
            for item in batch {
                g.items.entry(item.task_id.clone()).or_insert(item);
            }
            if let Some(e) = earliest {
                g.batch_started_at = Some(match g.batch_started_at {
                    Some(cur) => cur.min(e),
                    None => e,
                });
            }
            return false;
        }
        let mut target_order: Vec<ResponseAudioTarget> = Vec::new();
        let mut by_target: HashMap<ResponseAudioTarget, Vec<PendingNotification>> = HashMap::new();
        for item in batch {
            if !by_target.contains_key(&item.audio_target) {
                target_order.push(item.audio_target);
            }
            by_target.entry(item.audio_target).or_default().push(item);
        }
        for target in target_order {
            if let Some(items) = by_target.remove(&target) {
                let phrase = Self::format_batch_phrase(&items);
                if !phrase.is_empty() {
                    let _ = (self.speak_fn)(phrase, target).await;
                }
            }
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
