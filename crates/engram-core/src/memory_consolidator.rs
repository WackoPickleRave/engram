//! SQLite-driven Background Memory Consolidator: reads unconsolidated delta messages per
//! `thread_id` from `ConversationDb`, runs a silent tool-free OpenCode turn (`-notools` model
//! variant) with the thread's `rolling_summary` to extract Topics, Facts, Episode updates,
//! importance scores, and weighted edges, verifies Qdrant durability, and only then commits
//! SQLite consolidation watermarks.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{Local, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{oneshot, Mutex};
use tracing::{info, warn};

use crate::db::{ConversationDb, MessageRow};
use crate::memory::{redact_secrets, truncate_head_tail_utf8, HistoryTurnEntry};
use crate::opencode::client::{OpenCodeClient, PromptDelivery, PromptOptions};
use crate::qdrant_memory::{normalize_node_id, QdrantMemoryStore, UpsertMemoryInput};

pub const MAX_CONSOLIDATION_ATTEMPTS: u32 = 3;
const CONSOLIDATION_BACKOFF_SECS: [u64; 3] = [30, 120, 300];
const EPISODE_BODY_HEAD_BYTES: usize = 4 * 1024;
const EPISODE_BODY_TAIL_BYTES: usize = 12 * 1024;

pub const MEMORY_CONSOLIDATOR_INSTRUCTIONS: &str = "\
Ты — фоновый архитектор долговременной графовой памяти голосового ассистента ENGRAM. \
НЕ вызывай shell-команды, НЕ редактируй файлы и НЕ вызывай внешние инструменты. \
Проанализируй завершённую беседу владельца с ENGRAM и верни СТРОГО ОДИН валидный JSON-объект (без пояснений вокруг). \
\n\nПравила структурирования памяти:\n\
1. Твоя цель — строить чистый смысловой граф крупных ТЕМ (`topics`), БЕСЕД (`episode`) и долговечных ФАКТОВ (`facts`), а НЕ календарный лог и НЕ свалку микро-тем.\n\
2. Если в диалоге только пустая техническая команда без смысла для памяти (например «стоп», «пауза», «громче», «выключи»), верни `{\"skip\": true}`.\n\
3. `episode`: для содержательного общения создай или обнови 1 узел `episode` (короткое осмысленное название с указанием конкретной игры/сервиса/проекта, если они ясны из контекста; `summary` — цельная выжимка 1–3 предложения с учётом предыдущего краткого содержания этой беседы, если оно передано; `importance` от 0.1 до 1.0, непустые `tags`, `concepts`).\n\
4. `topics` (КРИТИЧНО — МАСШТАБ ТЕМ): выделяй 1–2 (максимум 3) **крупные устойчивые темы** — домены, проекты, конкретные игры, сервисы или сферы жизни (примеры масштаба: `topic:music`, `topic:browser`, `topic:engram`, `topic:personal`, `topic:smart-home`, `topic:work`). \
НИКОГДА не создавай отдельную тему `topic:*` под разовый игровой квест, конкретный трек или одну мелкую ошибку — они относятся к `episode`/`facts` внутри крупной темы. Всегда переиспользуй существующую крупную тему из контекста, если она подходит.\n\
5. `facts` (ТОЛЬКО ДОЛГОВЕЧНОЕ): выделяй 0–4 действительно долговечных факта о владельце — предпочтения, привычки, важные решения/игровой выбор, текущий прогресс, люди, устройства, проекты или проверенные рабочие технические решения (`memory:<латинский-слаг>`). \
НЕ сохраняй в `facts` сиюминутные просьбы («продолжи по гайду», «включи трек») и подробный пересказ справочных ответов ассистента из интернета/гайдов — детали разговора остаются в `episode`. \
У каждого факта обязательны непустые `tags` (включая категорию и конкретную игру/сервис/проект) и минимум одна связь в `edges` к крупной теме `topic:...` (без узлов-сирот). Если новый факт отменяет или обновляет старый из контекста — укажи старый id в `supersedes` и `superseded_ids`.\n\
6. САМОЕ ВАЖНОЕ — ВЕСА И СУЩНОСТИ:\n\
   - В `concepts` каждого узла укажи 5–10 ключевых смысловых понятий и синонимов (на русском и английском в нижнем регистре, обязательно включая название конкретной игры/сервиса/проекта, например `youtube music`, `браузер`, `умный дом`) с числовыми весами `0.1..1.0` для поиска в Qdrant.\n\
   - В `edges` обязательно свяжи `\"episode\"` с `topic:...` и `memory:...`, а каждый `memory:...` — минимум с одной крупной `topic:...`, указав `weight` (`0.1..1.0`) и осмысленную подпись `relation` по-русски (например: «обсуждалась тема», «принято решение», «предпочтение владельца», «решает проблему», «относится к теме»).";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConsolidationResultSummary {
    pub skipped: bool,
    pub episode_id: Option<String>,
    pub topics_upserted: usize,
    pub facts_upserted: usize,
    pub edges_created: usize,
}

#[derive(Debug, Default, Deserialize)]
pub struct GptConsolidationPayload {
    #[serde(default)]
    pub skip: bool,
    #[serde(default)]
    pub episode: Option<GptEpisodeSpec>,
    #[serde(default)]
    pub topics: Vec<GptTopicSpec>,
    #[serde(default)]
    pub facts: Vec<GptFactSpec>,
    #[serde(default)]
    pub superseded_ids: Vec<String>,
    #[serde(default)]
    pub edges: Vec<GptEdgeSpec>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GptEpisodeSpec {
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default = "default_ep_imp")]
    pub importance: f32,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub concepts: BTreeMap<String, f32>,
}

fn default_ep_imp() -> f32 {
    0.68
}

fn default_topic_imp() -> f32 {
    0.82
}

fn default_fact_imp() -> f32 {
    0.78
}

fn default_edge_w() -> f32 {
    0.8
}

#[derive(Debug, Clone, Deserialize)]
pub struct GptTopicSpec {
    #[serde(default)]
    pub id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default = "default_topic_imp")]
    pub importance: f32,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub concepts: BTreeMap<String, f32>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GptFactSpec {
    #[serde(default)]
    pub id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default = "default_fact_imp")]
    pub importance: f32,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub concepts: BTreeMap<String, f32>,
    #[serde(default)]
    pub supersedes: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GptEdgeSpec {
    pub source: String,
    pub target: String,
    #[serde(default = "default_edge_w")]
    pub weight: f32,
    #[serde(default)]
    pub relation: String,
}

struct InFlightConsolidation {
    output: String,
    done_tx: Option<oneshot::Sender<Result<String, String>>>,
}

struct RunningGuard<'a>(&'a AtomicBool);

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

pub struct MemoryConsolidator {
    store: Arc<QdrantMemoryStore>,
    opencode: Arc<OpenCodeClient>,
    db: Arc<ConversationDb>,
    max_turns_per_batch: usize,
    in_flight: Mutex<HashMap<String, InFlightConsolidation>>,
    run_lock: Mutex<()>,
    running: AtomicBool,
    thread_backoff: Mutex<HashMap<String, Instant>>,
}

impl MemoryConsolidator {
    pub async fn new(
        store: Arc<QdrantMemoryStore>,
        opencode: Arc<OpenCodeClient>,
        db: Arc<ConversationDb>,
        max_turns_per_batch: usize,
    ) -> Arc<Self> {
        let consolidator = Arc::new(Self {
            store,
            opencode: Arc::clone(&opencode),
            db,
            max_turns_per_batch: max_turns_per_batch.clamp(1, 50),
            in_flight: Mutex::new(HashMap::new()),
            run_lock: Mutex::new(()),
            running: AtomicBool::new(false),
            thread_backoff: Mutex::new(HashMap::new()),
        });

        let c_delta = Arc::clone(&consolidator);
        opencode
            .on_agent_delta(Arc::new(move |sid, _turn_id, delta| {
                let c = Arc::clone(&c_delta);
                Box::pin(async move {
                    let mut map = c.in_flight.lock().await;
                    if let Some(slot) = map.get_mut(&sid) {
                        slot.output.push_str(&delta);
                    }
                })
            }))
            .await;

        let c_msg = Arc::clone(&consolidator);
        opencode
            .on_agent_message_completed(Arc::new(move |sid, _turn_id, text_opt| {
                let c = Arc::clone(&c_msg);
                Box::pin(async move {
                    if let Some(full) = text_opt {
                        let mut map = c.in_flight.lock().await;
                        if let Some(slot) = map.get_mut(&sid) {
                            if slot.output.trim().is_empty() || full.len() > slot.output.len() {
                                slot.output = full;
                            }
                        }
                    }
                })
            }))
            .await;

        let c_done = Arc::clone(&consolidator);
        opencode
            .on_turn_completed(Arc::new(move |sid, _turn_id, params| {
                let c = Arc::clone(&c_done);
                Box::pin(async move {
                    let entry = c.in_flight.lock().await.remove(&sid);
                    if let Some(mut slot) = entry {
                        if slot.output.trim().is_empty() {
                            if let Some(fallback) = extract_turn_text_fallback(&params) {
                                slot.output = fallback;
                            }
                        }
                        if let Some(tx) = slot.done_tx.take() {
                            let _ = tx.send(Ok(slot.output));
                        }
                    }
                })
            }))
            .await;

        let c_disc = Arc::clone(&consolidator);
        opencode
            .on_disconnected(Arc::new(move |reason| {
                let c = Arc::clone(&c_disc);
                Box::pin(async move {
                    let mut map = c.in_flight.lock().await;
                    for (_, mut slot) in map.drain() {
                        if let Some(tx) = slot.done_tx.take() {
                            let _ = tx.send(Err(format!("OpenCode disconnected: {reason}")));
                        }
                    }
                })
            }))
            .await;

        consolidator
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Returns the shortest remaining per-thread retry backoff delay, if any thread is backed off.
    pub async fn next_backoff_delay(&self) -> Option<Duration> {
        let now = Instant::now();
        let mut map = self.thread_backoff.lock().await;
        map.retain(|_, until| *until > now);
        map.values().map(|until| until.saturating_duration_since(now)).min()
    }

    /// Immediately consolidates all pending SQLite dialogue deltas (used by `/api/memory/consolidate`,
    /// manual thread resets, and tests; bypasses per-thread failure backoff).
    pub async fn flush_now(&self) -> anyhow::Result<ConsolidationResultSummary> {
        self.flush_internal(false).await
    }

    /// Consolidates pending SQLite dialogue deltas during `FsmState::Idle`, honoring per-thread
    /// exponential retry backoff (`30s -> 120s -> 300s`).
    pub async fn flush_idle(&self) -> anyhow::Result<ConsolidationResultSummary> {
        self.flush_internal(true).await
    }

    async fn flush_internal(
        &self,
        respect_backoff: bool,
    ) -> anyhow::Result<ConsolidationResultSummary> {
        let _guard = self.run_lock.lock().await;
        self.running.store(true, Ordering::SeqCst);
        let _running_guard = RunningGuard(&self.running);

        let threads = self
            .db
            .fetch_threads_with_unconsolidated(MAX_CONSOLIDATION_ATTEMPTS)
            .await?;
        if threads.is_empty() {
            return Ok(ConsolidationResultSummary::default());
        }

        let msg_limit = self.max_turns_per_batch.saturating_mul(2).clamp(2, 100);
        let mut aggregate = ConsolidationResultSummary::default();
        let mut any_processed = false;
        let mut any_non_skipped = false;
        let mut last_err: Option<anyhow::Error> = None;

        for thread in threads {
            if respect_backoff {
                let now = Instant::now();
                let backed_off = self
                    .thread_backoff
                    .lock()
                    .await
                    .get(&thread.id)
                    .is_some_and(|until| *until > now);
                if backed_off {
                    continue;
                }
            }

            let mut rolling_summary = thread.rolling_summary.clone();

            loop {
                let msgs = self
                    .db
                    .fetch_unconsolidated_messages(&thread.id, MAX_CONSOLIDATION_ATTEMPTS, msg_limit)
                    .await?;
                if msgs.is_empty() {
                    break;
                }
                let seqs: Vec<i64> = msgs.iter().map(|m| m.seq).collect();
                let now_ms = chrono::Utc::now().timestamp_millis();

                if is_noise_only_batch(&msgs) {
                    self.db
                        .mark_messages_consolidated(&seqs, now_ms, &thread.id, None)
                        .await?;
                    self.thread_backoff.lock().await.remove(&thread.id);
                    any_processed = true;
                    info!(
                        thread_id = %thread.id,
                        messages = seqs.len(),
                        "Marked utility/noise micro-turns consolidated locally without LLM call"
                    );
                    if msgs.len() < msg_limit {
                        break;
                    }
                    continue;
                }

                let transcript = format_messages_for_gpt(&msgs);
                match self
                    .consolidate_thread_delta(
                        &thread.episode_id,
                        rolling_summary.as_deref(),
                        &transcript,
                    )
                    .await
                {
                    Ok((batch_summary, new_summary)) => {
                        self.db
                            .mark_messages_consolidated(
                                &seqs,
                                now_ms,
                                &thread.id,
                                new_summary.as_deref(),
                            )
                            .await?;
                        self.thread_backoff.lock().await.remove(&thread.id);
                        if new_summary.is_some() {
                            rolling_summary = new_summary;
                        }
                        any_processed = true;
                        if !batch_summary.skipped {
                            any_non_skipped = true;
                        }
                        if batch_summary.episode_id.is_some() {
                            aggregate.episode_id = batch_summary.episode_id;
                        }
                        aggregate.topics_upserted += batch_summary.topics_upserted;
                        aggregate.facts_upserted += batch_summary.facts_upserted;
                        aggregate.edges_created += batch_summary.edges_created;

                        info!(
                            thread_id = %thread.id,
                            messages = seqs.len(),
                            skipped = batch_summary.skipped,
                            episode = ?aggregate.episode_id,
                            topics = batch_summary.topics_upserted,
                            facts = batch_summary.facts_upserted,
                            edges = batch_summary.edges_created,
                            "Consolidated SQLite dialogue delta into Qdrant"
                        );
                        if msgs.len() < msg_limit {
                            break;
                        }
                    }
                    Err(err) => {
                        let next_attempt = msgs
                            .iter()
                            .map(|m| m.consolidation_attempts)
                            .max()
                            .unwrap_or(0)
                            .saturating_add(1);
                        if let Err(db_err) = self
                            .db
                            .record_consolidation_failure(&seqs, &err.to_string())
                            .await
                        {
                            warn!(
                                thread_id = %thread.id,
                                "Failed to record consolidation failure in SQLite: {db_err}"
                            );
                        }
                        let backoff_idx = (next_attempt as usize)
                            .saturating_sub(1)
                            .min(CONSOLIDATION_BACKOFF_SECS.len() - 1);
                        let backoff_sec = CONSOLIDATION_BACKOFF_SECS[backoff_idx];
                        self.thread_backoff.lock().await.insert(
                            thread.id.clone(),
                            Instant::now() + Duration::from_secs(backoff_sec),
                        );
                        warn!(
                            thread_id = %thread.id,
                            attempts = next_attempt,
                            backoff_sec,
                            "SQLite memory consolidation failed: {err}"
                        );
                        last_err = Some(err);
                        break;
                    }
                }
            }
        }

        if !any_processed {
            if let Some(err) = last_err {
                return Err(err);
            }
        }
        aggregate.skipped = any_processed && !any_non_skipped;
        Ok(aggregate)
    }

    async fn consolidate_thread_delta(
        &self,
        stable_episode_id: &str,
        rolling_summary: Option<&str>,
        transcript: &str,
    ) -> anyhow::Result<(ConsolidationResultSummary, Option<String>)> {
        let context = self.store.context_for_consolidation(transcript).await;
        let prompt = build_consolidation_prompt(&context, rolling_summary, transcript);
        let raw_json = self.run_gpt_extraction(&prompt).await?;
        let parsed = parse_gpt_consolidation_json(&raw_json)?;
        apply_consolidation_payload_for_thread(
            &self.store,
            &parsed,
            transcript,
            Some(stable_episode_id),
        )
        .await
    }

    pub async fn consolidate_turns(
        &self,
        turns: &[HistoryTurnEntry],
    ) -> anyhow::Result<ConsolidationResultSummary> {
        if turns.is_empty() {
            return Ok(ConsolidationResultSummary::default());
        }

        let transcript = format_dialogue_for_gpt(turns);
        let context = self.store.context_for_consolidation(&transcript).await;
        let prompt = build_consolidation_prompt(&context, None, &transcript);

        let raw_json = self.run_gpt_extraction(&prompt).await?;
        let parsed = parse_gpt_consolidation_json(&raw_json)?;
        let (summary, _) =
            apply_consolidation_payload_for_thread(&self.store, &parsed, &transcript, None).await?;

        info!(
            "Consolidated dialogue episode into Qdrant: skipped={}, episode={:?}, topics={}, facts={}, edges={}",
            summary.skipped,
            summary.episode_id,
            summary.topics_upserted,
            summary.facts_upserted,
            summary.edges_created
        );
        Ok(summary)
    }

    async fn run_gpt_extraction(&self, prompt: &str) -> anyhow::Result<String> {
        let session_id = self
            .opencode
            .create_session_with_agent(
                MEMORY_CONSOLIDATOR_INSTRUCTIONS,
                None,
                Some("memory-consolidation"),
                Some(crate::opencode::client::AGENT_CONSOLIDATOR),
            )
            .await?;

        let (done_tx, done_rx) = oneshot::channel();
        self.in_flight.lock().await.insert(
            session_id.clone(),
            InFlightConsolidation {
                output: String::new(),
                done_tx: Some(done_tx),
            },
        );

        // Use the `-notools` model variant so tool-free consolidation never sends `tool_choice: "auto"`.
        let notools_model = self.opencode.config().full_notools_model_id();
        let prompt_opts = PromptOptions {
            delivery: PromptDelivery::Queue,
            model: Some(notools_model),
            system: Some(MEMORY_CONSOLIDATOR_INSTRUCTIONS.to_string()),
            reasoning_effort: Some("low".to_string()),
            reasoning_summary: Some("none".to_string()),
        };

        if let Err(err) = self
            .opencode
            .send_prompt(&session_id, prompt, prompt_opts)
            .await
        {
            self.in_flight.lock().await.remove(&session_id);
            let _ = self.opencode.delete_session(&session_id).await;
            return Err(err);
        }

        let res = match tokio::time::timeout(Duration::from_secs(75), done_rx).await {
            Ok(Ok(Ok(text))) => Ok(text),
            Ok(Ok(Err(err))) => Err(anyhow::anyhow!(err)),
            Ok(Err(_)) => Err(anyhow::anyhow!("Consolidator completion channel dropped")),
            Err(_) => {
                self.in_flight.lock().await.remove(&session_id);
                Err(anyhow::anyhow!(
                    "Background memory consolidation timed out"
                ))
            }
        };
        let _ = self.opencode.delete_session(&session_id).await;
        res
    }
}

fn normalize_noise_phrase(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_alphanumeric() || c.is_whitespace() {
                c.to_lowercase().next().unwrap_or(c)
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_trivial_utility_user_phrase(raw: &str) -> bool {
    let norm = normalize_noise_phrase(raw);
    if norm.is_empty() {
        return true;
    }
    if norm.chars().count() > 48 {
        return false;
    }
    matches!(
        norm.as_str(),
        "привет"
            | "приветик"
            | "здравствуй"
            | "здравствуйте"
            | "доброе утро"
            | "добрый день"
            | "добрый вечер"
            | "спокойной ночи"
            | "пока"
            | "до свидания"
            | "хай"
            | "hello"
            | "hi"
            | "hey"
            | "спасибо"
            | "благодарю"
            | "понял"
            | "понятно"
            | "окей"
            | "ок"
            | "хорошо"
            | "ладно"
            | "ясно"
            | "супер"
            | "отлично"
            | "круто"
            | "да"
            | "нет"
            | "ага"
            | "угу"
            | "thanks"
            | "thank you"
            | "ok"
            | "okay"
            | "стоп"
            | "пауза"
            | "тише"
            | "громче"
            | "дальше"
            | "следующий"
            | "хватит"
            | "отмена"
            | "сколько времени"
            | "который час"
            | "какое сегодня число"
            | "какой сегодня день"
            | "какая сегодня дата"
            | "ты тут"
            | "ты здесь"
            | "проверка"
            | "тест"
            | "раз два три"
            | "test"
    )
}

/// Conservative zero-LLM noise filter: returns `true` only when every user message in the pending
/// batch is a trivial greeting, acknowledgment, or time/utility micro-check and no assistant reply
/// carries substantive length.
pub fn is_noise_only_batch(msgs: &[MessageRow]) -> bool {
    if msgs.is_empty() {
        return false;
    }
    let mut saw_user = false;
    for m in msgs {
        let trimmed = m.content.trim();
        match m.role.as_str() {
            "user" => {
                saw_user = true;
                if !is_trivial_utility_user_phrase(trimmed) {
                    return false;
                }
            }
            "assistant" => {
                if trimmed.chars().count() > 140 {
                    return false;
                }
            }
            _ => {
                if m.kind.as_deref() == Some("task_event") && !trimmed.is_empty() {
                    return false;
                }
                if !trimmed.is_empty() && trimmed.chars().count() > 80 {
                    return false;
                }
            }
        }
    }
    saw_user || msgs.iter().all(|m| m.content.trim().chars().count() <= 24)
}

fn format_ts_ms(ts_ms: i64) -> String {
    Local
        .timestamp_millis_opt(ts_ms)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "1970-01-01 00:00".to_string())
}

fn format_messages_for_gpt(msgs: &[MessageRow]) -> String {
    let mut blocks = Vec::with_capacity(msgs.len());
    for m in msgs {
        let ts = format_ts_ms(m.created_at_ms);
        let text = redact_secrets(m.content.trim());
        if text.is_empty() {
            continue;
        }
        let speaker = if m.kind.as_deref() == Some("task_event") {
            "Фоновая задача"
        } else {
            match m.role.as_str() {
                "user" => "Пользователь",
                "assistant" => "ENGRAM",
                other => other,
            }
        };
        blocks.push(format!("**[{ts}] {speaker}:** {text}"));
    }
    blocks.join("\n\n")
}

fn format_dialogue_for_gpt(turns: &[HistoryTurnEntry]) -> String {
    let mut blocks = Vec::with_capacity(turns.len());
    for t in turns {
        let ts = t.timestamp.format("%Y-%m-%d %H:%M").to_string();
        let u = redact_secrets(t.user_text.trim());
        let a = redact_secrets(t.assistant_text.trim());
        blocks.push(format!("**[{ts}] Пользователь:** {u}\n**ENGRAM:** {a}"));
    }
    blocks.join("\n\n")
}

fn build_consolidation_prompt(
    existing_context: &str,
    rolling_summary: Option<&str>,
    dialogue_md: &str,
) -> String {
    let prior_section = rolling_summary
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            format!(
                "### Краткое содержание предыдущих частей этой же беседы\n\
                 {}\n\
                 (Обнови `episode.summary` так, чтобы оно кратко объединяло предыдущий контекст и новые реплики.)\n\n",
                redact_secrets(s)
            )
        })
        .unwrap_or_default();

    format!(
        "### Контекст существующей памяти (Qdrant)\n\
         {existing_context}\n\n\
         {prior_section}\
         ### Новые реплики беседы\n\
         {dialogue_md}\n\n\
         ### Формат ответа (строго JSON без комментариев)\n\
         ```json\n\
         {{\n  \
           \"skip\": false,\n  \
           \"episode\": {{\n    \
             \"title\": \"Короткое смысловое название беседы\",\n    \
             \"summary\": \"1-3 предложения о сути обсуждения и результате\",\n    \
             \"importance\": 0.75,\n    \
             \"tags\": [\"тег1\", \"тег2\"],\n    \
             \"concepts\": {{\"главный смысл\": 0.95, \"синоним\": 0.8, \"сущность\": 0.85}}\n  \
           }},\n  \
           \"topics\": [\n    \
             {{\n      \
               \"id\": \"topic:broad-domain-or-project\",\n      \
               \"title\": \"Крупная тема (игра, сервис, проект или домен)\",\n      \
               \"summary\": \"О чём это устойчивое направление общения\",\n      \
               \"importance\": 0.88,\n      \
               \"tags\": [\"категория\", \"сущность\"],\n      \
               \"concepts\": {{\"название темы\": 1.0, \"синоним\": 0.85}}\n    \
             }}\n  \
           ],\n  \
           \"facts\": [\n    \
             {{\n      \
               \"id\": \"memory:slug\",\n      \
               \"title\": \"Короткий долговечный факт, предпочтение или решение\",\n      \
               \"summary\": \"Точная формулировка устойчивого факта, выбора или рабочего фикса\",\n      \
               \"importance\": 0.82,\n      \
               \"tags\": [\"категория\", \"сущность\"],\n      \
               \"concepts\": {{\"факт\": 0.95, \"сущность\": 0.9, \"деталь\": 0.8}},\n      \
               \"supersedes\": []\n    \
             }}\n  \
           ],\n  \
           \"superseded_ids\": [],\n  \
           \"edges\": [\n    \
             {{\"source\": \"episode\", \"target\": \"topic:broad-domain-or-project\", \"weight\": 0.92, \"relation\": \"обсуждалась тема\"}},\n    \
             {{\"source\": \"episode\", \"target\": \"memory:slug\", \"weight\": 0.88, \"relation\": \"выявлен факт\"}},\n    \
             {{\"source\": \"memory:slug\", \"target\": \"topic:broad-domain-or-project\", \"weight\": 0.90, \"relation\": \"относится к теме\"}}\n  \
           ]\n\
         }}\n\
         ```"
    )
}

fn extract_turn_text_fallback(params: &Value) -> Option<String> {
    if let Some(items) = params
        .pointer("/turn/items")
        .or_else(|| params.get("items"))
        .and_then(|v| v.as_array())
    {
        for item in items.iter().rev() {
            if let Some(txt) = item
                .get("text")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                return Some(txt.to_string());
            }
        }
    }
    params
        .get("text")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

/// Extracts and parses the GPT consolidation JSON object even if fenced in markdown blocks.
pub fn parse_gpt_consolidation_json(raw: &str) -> anyhow::Result<GptConsolidationPayload> {
    let trimmed = raw.trim();
    if let Ok(direct) = serde_json::from_str::<GptConsolidationPayload>(trimmed) {
        return Ok(direct);
    }

    let first_brace = trimmed
        .find('{')
        .ok_or_else(|| anyhow::anyhow!("No JSON object found in GPT consolidation output"))?;
    let last_brace = trimmed
        .rfind('}')
        .ok_or_else(|| anyhow::anyhow!("Unclosed JSON object in GPT consolidation output"))?;
    if last_brace <= first_brace {
        anyhow::bail!("Malformed JSON braces in GPT consolidation output");
    }

    let slice = &trimmed[first_brace..=last_brace];
    let parsed: GptConsolidationPayload = serde_json::from_str(slice)?;
    Ok(parsed)
}

/// Commits a parsed `GptConsolidationPayload` into `QdrantMemoryStore` using an optional stable
/// thread `episode_id`, verifies Qdrant sync durability, and returns the consolidation summary
/// plus the updated rolling episode summary.
pub async fn apply_consolidation_payload_for_thread(
    store: &QdrantMemoryStore,
    payload: &GptConsolidationPayload,
    dialogue_transcript: &str,
    stable_episode_id: Option<&str>,
) -> anyhow::Result<(ConsolidationResultSummary, Option<String>)> {
    if payload.skip {
        return Ok((
            ConsolidationResultSummary {
                skipped: true,
                ..Default::default()
            },
            None,
        ));
    }

    let mut id_remap: HashMap<String, String> = HashMap::new();
    let mut touched_ids: Vec<String> = Vec::new();
    let mut topics_upserted = 0usize;
    let mut facts_upserted = 0usize;

    // 1. Upsert Topics first so Edges from Episode & Facts resolve cleanly.
    for topic in &payload.topics {
        if topic.title.trim().is_empty() {
            continue;
        }
        let raw_key = topic.id.clone().unwrap_or_else(|| topic.title.clone());
        let saved = store
            .upsert_node(UpsertMemoryInput {
                id: topic.id.clone(),
                group: "topic".to_string(),
                title: topic.title.clone(),
                summary: topic.summary.clone(),
                body: topic.summary.clone(),
                importance: topic.importance,
                tags: topic.tags.clone(),
                concepts: topic.concepts.clone(),
                edges: Vec::new(),
                supersedes: Vec::new(),
            })
            .await;
        touched_ids.push(saved.id.clone());
        id_remap.insert(raw_key, saved.id.clone());
        if let Some(orig) = &topic.id {
            id_remap.insert(orig.clone(), saved.id.clone());
        }
        topics_upserted += 1;
    }

    // 2. Upsert Facts (including top-level `superseded_ids`).
    for (idx, fact) in payload.facts.iter().enumerate() {
        if fact.title.trim().is_empty() {
            continue;
        }
        let mut supersedes = fact.supersedes.clone();
        if idx == 0 {
            for sid in &payload.superseded_ids {
                if !supersedes.contains(sid) {
                    supersedes.push(sid.clone());
                }
            }
        }
        let raw_key = fact.id.clone().unwrap_or_else(|| fact.title.clone());
        let saved = store
            .upsert_node(UpsertMemoryInput {
                id: fact.id.clone(),
                group: "memory".to_string(),
                title: fact.title.clone(),
                summary: fact.summary.clone(),
                body: fact.summary.clone(),
                importance: fact.importance,
                tags: fact.tags.clone(),
                concepts: fact.concepts.clone(),
                edges: Vec::new(),
                supersedes: supersedes.clone(),
            })
            .await;
        touched_ids.push(saved.id.clone());
        for old_id in supersedes {
            let normalized = store.resolve_node_id(&old_id).await;
            if !normalized.is_empty() {
                touched_ids.push(normalized);
            }
        }
        id_remap.insert(raw_key, saved.id.clone());
        if let Some(orig) = &fact.id {
            id_remap.insert(orig.clone(), saved.id.clone());
        }
        facts_upserted += 1;
    }

    // 3. Upsert the Episode node (merging incremental delta transcripts onto the stable thread episode).
    let mut episode_id_opt = None;
    let mut updated_rolling_summary = None;
    if let Some(ep) = &payload.episode {
        if !ep.title.trim().is_empty() {
            let ep_id = normalize_node_id(stable_episode_id, "episode", &ep.title);
            let redacted_delta = truncate_head_tail_utf8(
                &redact_secrets(dialogue_transcript.trim()),
                EPISODE_BODY_HEAD_BYTES,
                EPISODE_BODY_TAIL_BYTES,
            );
            let combined_body = if let Some(existing) = store.get_node(&ep_id).await {
                if existing.body.trim().is_empty() {
                    dialogue_transcript.to_string()
                } else if !redacted_delta.is_empty() && existing.body.contains(&redacted_delta) {
                    // Idempotent on retry after Qdrant 503: delta was already merged into the local cache.
                    existing.body
                } else {
                    let merged = format!("{}\n\n{}", existing.body.trim(), dialogue_transcript);
                    truncate_head_tail_utf8(
                        &merged,
                        EPISODE_BODY_HEAD_BYTES,
                        EPISODE_BODY_TAIL_BYTES,
                    )
                }
            } else {
                truncate_head_tail_utf8(
                    dialogue_transcript,
                    EPISODE_BODY_HEAD_BYTES,
                    EPISODE_BODY_TAIL_BYTES,
                )
            };

            let saved_ep = store
                .upsert_node(UpsertMemoryInput {
                    id: Some(ep_id),
                    group: "episode".to_string(),
                    title: ep.title.clone(),
                    summary: ep.summary.clone(),
                    body: combined_body,
                    importance: ep.importance,
                    tags: ep.tags.clone(),
                    concepts: ep.concepts.clone(),
                    edges: Vec::new(),
                    supersedes: Vec::new(),
                })
                .await;
            touched_ids.push(saved_ep.id.clone());
            id_remap.insert("episode".to_string(), saved_ep.id.clone());
            id_remap.insert("current_episode".to_string(), saved_ep.id.clone());
            if !saved_ep.summary.trim().is_empty() {
                updated_rolling_summary = Some(saved_ep.summary.clone());
            }
            episode_id_opt = Some(saved_ep.id);
        }
    }

    // 4. Apply all GPT-assigned weighted edges (plus ensure episode connects to extracted topics/facts).
    let mut edges_created = 0usize;
    let resolve = |raw: &str| -> String {
        let t = raw.trim();
        id_remap.get(t).cloned().unwrap_or_else(|| t.to_string())
    };

    for edge in &payload.edges {
        let src = resolve(&edge.source);
        let dst = resolve(&edge.target);
        if src.is_empty() || dst.is_empty() || src == dst {
            continue;
        }
        if let Ok(true) = store
            .link_nodes(crate::qdrant_memory::LinkMemoryInput {
                source: src.clone(),
                target: dst,
                weight: edge.weight,
                relation: if edge.relation.trim().is_empty() {
                    "связано".to_string()
                } else {
                    edge.relation.clone()
                },
            })
            .await
        {
            let resolved_src = store.resolve_node_id(&src).await;
            if !resolved_src.is_empty() {
                touched_ids.push(resolved_src);
            }
            edges_created += 1;
        }
    }

    // Guarantee that every Topic & Fact extracted in this session is linked to the Episode even if GPT omitted an edge.
    if let Some(ep_id) = &episode_id_opt {
        for topic in &payload.topics {
            let key = topic.id.as_deref().unwrap_or(&topic.title);
            if let Some(tid) = id_remap.get(key) {
                let _ = store
                    .link_nodes(crate::qdrant_memory::LinkMemoryInput {
                        source: ep_id.clone(),
                        target: tid.clone(),
                        weight: 0.88,
                        relation: "обсуждалась тема".to_string(),
                    })
                    .await;
            }
        }
        for fact in &payload.facts {
            let key = fact.id.as_deref().unwrap_or(&fact.title);
            if let Some(fid) = id_remap.get(key) {
                let _ = store
                    .link_nodes(crate::qdrant_memory::LinkMemoryInput {
                        source: ep_id.clone(),
                        target: fid.clone(),
                        weight: 0.85,
                        relation: "выявлен факт".to_string(),
                    })
                    .await;
            }
        }
    }

    // Verify Qdrant accepted all modified nodes before caller commits SQLite watermarks.
    store.verify_nodes_synced(&touched_ids).await?;

    Ok((
        ConsolidationResultSummary {
            skipped: false,
            episode_id: episode_id_opt,
            topics_upserted,
            facts_upserted,
            edges_created,
        },
        updated_rolling_summary,
    ))
}

/// Backward-compatible helper used by direct payload tests.
pub async fn apply_consolidation_payload(
    store: &QdrantMemoryStore,
    payload: &GptConsolidationPayload,
    dialogue_transcript: &str,
) -> ConsolidationResultSummary {
    apply_consolidation_payload_for_thread(store, payload, dialogue_transcript, None)
        .await
        .map(|(summary, _)| summary)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{MemoryConfig, OpenCodeConfig};
    use crate::db::{NewMessage, NewThread};
    use crate::opencode::client::{InMemoryMockOpenCodeBackend, OpenCodeBackend};

    fn make_msg(id: &str, thread_id: &str, role: &str, content: &str, ts: i64) -> NewMessage {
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
    async fn consolidator_uses_notools_model_variant() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ConversationDb::open(dir.path().join("engram.db")).unwrap());
        let mem_cfg = MemoryConfig {
            obsidian_vault_path: dir.path().join("vault"),
            semantic_cache_file: dir.path().join("cache.json"),
            qdrant_mock: true,
            ..MemoryConfig::default()
        };
        let store = QdrantMemoryStore::new(mem_cfg, None);
        store.initialize().await;

        let mock = InMemoryMockOpenCodeBackend::new(true);
        mock.set_next_reply(r#"{"skip": true}"#).await;
        let opencode = OpenCodeClient::new(
            OpenCodeConfig::default(),
            None,
            Some(Arc::clone(&mock) as Arc<dyn OpenCodeBackend>),
        );
        opencode.start().await.unwrap();

        let consolidator = MemoryConsolidator::new(store, Arc::clone(&opencode), db, 4).await;
        let turn = HistoryTurnEntry::now("стоп", vec![], vec![], "Хорошо.");
        let summary = consolidator.consolidate_turns(&[turn]).await.unwrap();
        assert!(summary.skipped);

        let prompts = mock.recorded_prompts().await;
        assert_eq!(prompts.len(), 1);
        assert_eq!(
            prompts[0].opts.model.as_deref(),
            Some("qwen/qwen3.8-omni-flash-notools")
        );
        opencode.stop().await;
    }

    #[tokio::test]
    async fn sqlite_consolidator_skips_noise_merges_stable_episode_and_tracks_failures() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ConversationDb::open(dir.path().join("engram.db")).unwrap());
        let mem_cfg = MemoryConfig {
            obsidian_vault_path: dir.path().join("vault"),
            semantic_cache_file: dir.path().join("cache.json"),
            qdrant_mock: true,
            ..MemoryConfig::default()
        };
        let store = QdrantMemoryStore::new(mem_cfg, None);
        store.initialize().await;

        let mock = InMemoryMockOpenCodeBackend::new(true);
        let opencode = OpenCodeClient::new(
            OpenCodeConfig::default(),
            None,
            Some(Arc::clone(&mock) as Arc<dyn OpenCodeBackend>),
        );
        opencode.start().await.unwrap();

        let consolidator =
            MemoryConsolidator::new(Arc::clone(&store), Arc::clone(&opencode), Arc::clone(&db), 8)
                .await;

        let thr = db.create_thread(NewThread::new(1_700_000_000_000)).await.unwrap();

        // 1. Trivial noise turns are marked consolidated locally without hitting DashScope.
        db.insert_message(make_msg("n1", &thr.id, "user", "Привет!", 1000), None)
            .await
            .unwrap();
        db.insert_message(
            make_msg("n2", &thr.id, "assistant", "Привет! Чем помочь?", 1001),
            None,
        )
        .await
        .unwrap();
        let noise_summary = consolidator.flush_now().await.unwrap();
        assert!(noise_summary.skipped);
        assert!(mock.recorded_prompts().await.is_empty());
        assert_eq!(
            db.count_pending_memory_messages(MAX_CONSOLIDATION_ATTEMPTS)
                .await
                .unwrap(),
            0
        );

        // 2. First substantive delta updates the thread's stable episode + rolling_summary.
        db.insert_message(
            make_msg("m1", &thr.id, "user", "Я предпочитаю тёмный эспрессо утром", 2000),
            None,
        )
        .await
        .unwrap();
        db.insert_message(
            make_msg("m2", &thr.id, "assistant", "Запомнил предпочтение про эспрессо.", 2001),
            None,
        )
        .await
        .unwrap();
        mock.set_next_reply(
            r#"{
                "skip": false,
                "episode": {"title": "Кофейные предпочтения", "summary": "Владелец любит тёмный эспрессо по утрам.", "importance": 0.75, "tags": ["кофе"], "concepts": {"эспрессо": 0.95}},
                "topics": [{"id": "topic:personal", "title": "Личное", "summary": "Привычки владельца", "importance": 0.85, "tags": ["личное"], "concepts": {"привычки": 0.9}}],
                "facts": [],
                "edges": [{"source": "episode", "target": "topic:personal", "weight": 0.9, "relation": "обсуждалась тема"}]
            }"#,
        )
        .await;
        let first = consolidator.flush_now().await.unwrap();
        assert!(!first.skipped);
        let ep1 = first.episode_id.clone().expect("stable episode_id");
        let thr_after1 = db.get_thread(&thr.id).await.unwrap().unwrap();
        assert_eq!(
            thr_after1.rolling_summary.as_deref(),
            Some("Владелец любит тёмный эспрессо по утрам.")
        );

        // 3. Second delta on same thread passes previous rolling_summary and reuses the SAME episode_id.
        db.insert_message(
            make_msg("m3", &thr.id, "user", "А вечером обычно пью зелёный чай сенча", 3000),
            None,
        )
        .await
        .unwrap();
        db.insert_message(
            make_msg("m4", &thr.id, "assistant", "Хорошо, учту зелёный чай вечером.", 3001),
            None,
        )
        .await
        .unwrap();
        mock.set_next_reply(
            r#"{
                "skip": false,
                "episode": {"title": "Напитки владельца", "summary": "Утром тёмный эспрессо, вечером зелёный чай сенча.", "importance": 0.8, "tags": ["чай"], "concepts": {"сенча": 0.95}},
                "topics": [],
                "facts": [],
                "edges": []
            }"#,
        )
        .await;
        let second = consolidator.flush_now().await.unwrap();
        assert_eq!(second.episode_id.as_deref(), Some(ep1.as_str()));
        let prompts = mock.recorded_prompts().await;
        assert_eq!(prompts.len(), 2);
        assert!(prompts[1].text.contains("Владелец любит тёмный эспрессо по утрам."));
        let ep_node = store.get_node(&ep1).await.unwrap();
        assert!(ep_node.body.contains("тёмный эспрессо"));
        assert!(ep_node.body.contains("сенча"));

        // 4. Parse error increments consolidation_attempts and sets per-thread backoff without marking consolidated.
        db.insert_message(
            make_msg("m5", &thr.id, "user", "Расскажи про архитектуру Rust акторов", 4000),
            None,
        )
        .await
        .unwrap();
        mock.set_next_reply("NOT VALID JSON").await;
        assert!(consolidator.flush_now().await.is_err());
        assert!(consolidator.next_backoff_delay().await.is_some());
        let pending = db
            .fetch_unconsolidated_messages(&thr.id, MAX_CONSOLIDATION_ATTEMPTS, 10)
            .await
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].consolidation_attempts, 1);

        // flush_idle respects backoff and skips immediate retry.
        let idle_skipped = consolidator.flush_idle().await.unwrap();
        assert!(!idle_skipped.skipped);
        assert_eq!(mock.recorded_prompts().await.len(), 3);

        opencode.stop().await;
    }

    #[tokio::test]
    async fn consolidator_includes_task_event_result_summary_and_excludes_reasoning_summary() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ConversationDb::open(dir.path().join("engram.db")).unwrap());
        let mem_cfg = MemoryConfig {
            obsidian_vault_path: dir.path().join("vault"),
            semantic_cache_file: dir.path().join("cache.json"),
            qdrant_mock: true,
            ..MemoryConfig::default()
        };
        let store = QdrantMemoryStore::new(mem_cfg, None);
        store.initialize().await;

        let mock = InMemoryMockOpenCodeBackend::new(true);
        mock.set_next_reply(r#"{"skip": true}"#).await;
        let opencode = OpenCodeClient::new(
            OpenCodeConfig::default(),
            None,
            Some(Arc::clone(&mock) as Arc<dyn OpenCodeBackend>),
        );
        opencode.start().await.unwrap();

        let consolidator =
            MemoryConsolidator::new(Arc::clone(&store), Arc::clone(&opencode), Arc::clone(&db), 8)
                .await;

        let thr = db.create_thread(NewThread::new(1_700_000_000_000)).await.unwrap();
        // Pair a trivial user ack with a substantive completed task_event that also has reasoning_summary.
        db.insert_message(make_msg("u-ack", &thr.id, "user", "Спасибо", 5000), None)
            .await
            .unwrap();
        db.insert_message(
            NewMessage {
                id: "te-1".to_string(),
                thread_id: thr.id.clone(),
                turn_id: None,
                role: "system".to_string(),
                kind: Some("task_event".to_string()),
                channel: Some("background_task".to_string()),
                content: "Фоновая задача завершена: Аудит — Нашли утечку в воркере.".to_string(),
                reasoning_summary: Some(
                    "SECRET_CHAIN_OF_THOUGHT_MUST_NOT_ENTER_MEMORY_PROMPT".to_string(),
                ),
                choices_json: None,
                task_ref_json: None,
                interrupted: false,
                latency_json: None,
                created_at_ms: 5001,
                consolidate_eligible: true,
            },
            None,
        )
        .await
        .unwrap();

        let _ = consolidator.flush_now().await.unwrap();
        let prompts = mock.recorded_prompts().await;
        assert_eq!(prompts.len(), 1, "task_event must not be skipped as noise");
        assert!(prompts[0].text.contains("Фоновая задача"));
        assert!(prompts[0].text.contains("Нашли утечку в воркере."));
        assert!(
            !prompts[0]
                .text
                .contains("SECRET_CHAIN_OF_THOUGHT_MUST_NOT_ENTER_MEMORY_PROMPT"),
            "reasoning_summary must never be passed to consolidation prompt"
        );

        opencode.stop().await;
    }
}
