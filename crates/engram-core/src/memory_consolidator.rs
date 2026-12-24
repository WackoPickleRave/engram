//! Background Memory Consolidator: buffers completed voice turns into coherent dialogue
//! episodes, runs a silent tool-free OpenCode turn (`-notools` model variant) to extract Topics,
//! Facts, importance scores, weighted relationships, and Qdrant sparse concept weights, and
//! commits them to `QdrantMemoryStore`.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{oneshot, Mutex};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::memory::{redact_secrets, HistoryTurnEntry};
use crate::opencode::client::{OpenCodeClient, PromptDelivery, PromptOptions};
use crate::qdrant_memory::{normalize_node_id, QdrantMemoryStore, UpsertMemoryInput};

pub const MEMORY_CONSOLIDATOR_INSTRUCTIONS: &str = "\
Ты — фоновый архитектор долговременной графовой памяти голосового ассистента ENGRAM. \
НЕ вызывай shell-команды, НЕ редактируй файлы и НЕ вызывай внешние инструменты. \
Проанализируй завершённую беседу владельца с ENGRAM и верни СТРОГО ОДИН валидный JSON-объект (без пояснений вокруг). \
\n\nПравила структурирования памяти:\n\
1. Твоя цель — строить чистый смысловой граф крупных ТЕМ (`topics`), БЕСЕД (`episode`) и долговечных ФАКТОВ (`facts`), а НЕ календарный лог и НЕ свалку микро-тем.\n\
2. Если в диалоге только пустая техническая команда без смысла для памяти (например «стоп», «пауза», «громче», «выключи»), верни `{\"skip\": true}`.\n\
3. `episode`: для содержательного общения создай 1 узел `episode` (короткое осмысленное название с указанием конкретной игры/сервиса/проекта, если они ясны из контекста, выжимка сути и итога, `importance` от 0.1 до 1.0, непустые `tags`, `concepts`).\n\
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

struct BufferState {
    turns: Vec<HistoryTurnEntry>,
    timer: Option<JoinHandle<()>>,
}

pub struct MemoryConsolidator {
    store: Arc<QdrantMemoryStore>,
    opencode: Arc<OpenCodeClient>,
    idle_debounce: Duration,
    max_buffered_turns: usize,
    buffer: Mutex<BufferState>,
    in_flight: Mutex<HashMap<String, InFlightConsolidation>>,
    run_lock: Mutex<()>,
}

impl MemoryConsolidator {
    pub async fn new(
        store: Arc<QdrantMemoryStore>,
        opencode: Arc<OpenCodeClient>,
        idle_debounce_sec: f64,
        max_buffered_turns: usize,
    ) -> Arc<Self> {
        let consolidator = Arc::new(Self {
            store,
            opencode: Arc::clone(&opencode),
            idle_debounce: Duration::from_secs_f64(idle_debounce_sec.clamp(0.05, 600.0)),
            max_buffered_turns: max_buffered_turns.clamp(1, 50),
            buffer: Mutex::new(BufferState {
                turns: Vec::new(),
                timer: None,
            }),
            in_flight: Mutex::new(HashMap::new()),
            run_lock: Mutex::new(()),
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

    /// Queues a completed voice turn and resets the session idle timer so multi-turn back-and-forth
    /// dialogue is consolidated into a single coherent Episode node.
    pub fn enqueue_turn(self: &Arc<Self>, entry: HistoryTurnEntry) {
        if entry.user_text.trim().is_empty() && entry.assistant_text.trim().is_empty() {
            return;
        }
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let flush_immediately = {
                let mut g = this.buffer.lock().await;
                if let Some(h) = g.timer.take() {
                    h.abort();
                }
                g.turns.push(entry);
                if g.turns.len() >= this.max_buffered_turns {
                    true
                } else {
                    let delay = this.idle_debounce;
                    let c = Arc::clone(&this);
                    g.timer = Some(tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        if let Err(err) = c.flush_now().await {
                            warn!("Background GPT memory consolidation failed: {err}");
                        }
                    }));
                    false
                }
            };
            if flush_immediately {
                if let Err(err) = this.flush_now().await {
                    warn!("Immediate GPT memory consolidation failed: {err}");
                }
            }
        });
    }

    /// Immediately consolidates any buffered turns (can be invoked by `/api/memory/consolidate` or tests).
    pub async fn flush_now(&self) -> anyhow::Result<ConsolidationResultSummary> {
        let _guard = self.run_lock.lock().await;
        let batch = {
            let mut g = self.buffer.lock().await;
            if let Some(h) = g.timer.take() {
                h.abort();
            }
            if g.turns.is_empty() {
                return Ok(ConsolidationResultSummary::default());
            }
            std::mem::take(&mut g.turns)
        };

        self.consolidate_turns(&batch).await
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
        let prompt = build_consolidation_prompt(&context, &transcript);

        let raw_json = self.run_gpt_extraction(&prompt).await?;
        let parsed = parse_gpt_consolidation_json(&raw_json)?;
        let summary = apply_consolidation_payload(&self.store, &parsed, &transcript).await;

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
            .create_session(
                MEMORY_CONSOLIDATOR_INSTRUCTIONS,
                None,
                Some("memory-consolidation"),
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

fn format_dialogue_for_gpt(turns: &[HistoryTurnEntry]) -> String {
    let mut blocks = Vec::with_capacity(turns.len());
    for t in turns {
        let ts = t.timestamp.format("%Y-%m-%d %H:%M").to_string();
        let u = redact_secrets(t.user_text.trim());
        let a = redact_secrets(t.assistant_text.trim());
        blocks.push(format!(
            "**[{ts}] Пользователь:** {u}\n**ENGRAM:** {a}"
        ));
    }
    blocks.join("\n\n")
}

fn build_consolidation_prompt(existing_context: &str, dialogue_md: &str) -> String {
    format!(
        "### Контекст существующей памяти (Qdrant)\n\
         {existing_context}\n\n\
         ### Завершённая беседа\n\
         {dialogue_md}\n\n\
         ### Формат ответа (строго JSON без комментариев)\n\
         ```json\n\
         {{\n  \
           \"skip\": false,\n  \
           \"episode\": {{\n    \
             \"title\": \"Короткое смысловое название беседы\",\n    \
             \"summary\": \"1-2 предложения о сути обсуждения и результате\",\n    \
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
            if let Some(txt) = item.get("text").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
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

/// Commits a parsed `GptConsolidationPayload` into `QdrantMemoryStore`, resolving `"episode"`
/// placeholders, merging topics & facts, superseding outdated memories, and wiring weighted edges.
pub async fn apply_consolidation_payload(
    store: &QdrantMemoryStore,
    payload: &GptConsolidationPayload,
    dialogue_transcript: &str,
) -> ConsolidationResultSummary {
    if payload.skip {
        return ConsolidationResultSummary {
            skipped: true,
            ..Default::default()
        };
    }

    let mut id_remap: HashMap<String, String> = HashMap::new();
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
                supersedes,
            })
            .await;
        id_remap.insert(raw_key, saved.id.clone());
        if let Some(orig) = &fact.id {
            id_remap.insert(orig.clone(), saved.id.clone());
        }
        facts_upserted += 1;
    }

    // 3. Upsert the Episode node with the dialogue transcript body.
    let mut episode_id_opt = None;
    if let Some(ep) = &payload.episode {
        if !ep.title.trim().is_empty() {
            let ep_id = normalize_node_id(None, "episode", &ep.title);
            let saved_ep = store
                .upsert_node(UpsertMemoryInput {
                    id: Some(ep_id),
                    group: "episode".to_string(),
                    title: ep.title.clone(),
                    summary: ep.summary.clone(),
                    body: dialogue_transcript.to_string(),
                    importance: ep.importance,
                    tags: ep.tags.clone(),
                    concepts: ep.concepts.clone(),
                    edges: Vec::new(),
                    supersedes: Vec::new(),
                })
                .await;
            id_remap.insert("episode".to_string(), saved_ep.id.clone());
            id_remap.insert("current_episode".to_string(), saved_ep.id.clone());
            episode_id_opt = Some(saved_ep.id);
        }
    }

    // 4. Apply all GPT-assigned weighted edges (plus ensure episode connects to extracted topics/facts).
    let mut edges_created = 0usize;
    let resolve = |raw: &str| -> String {
        let t = raw.trim();
        id_remap
            .get(t)
            .cloned()
            .unwrap_or_else(|| t.to_string())
    };

    for edge in &payload.edges {
        let src = resolve(&edge.source);
        let dst = resolve(&edge.target);
        if src.is_empty() || dst.is_empty() || src == dst {
            continue;
        }
        if let Ok(true) = store
            .link_nodes(crate::qdrant_memory::LinkMemoryInput {
                source: src,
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

    ConsolidationResultSummary {
        skipped: false,
        episode_id: episode_id_opt,
        topics_upserted,
        facts_upserted,
        edges_created,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{MemoryConfig, OpenCodeConfig};
    use crate::opencode::client::{InMemoryMockOpenCodeBackend, OpenCodeBackend};

    #[tokio::test]
    async fn consolidator_uses_notools_model_variant() {
        let dir = tempfile::tempdir().unwrap();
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

        let consolidator = MemoryConsolidator::new(store, Arc::clone(&opencode), 0.1, 4).await;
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
}
