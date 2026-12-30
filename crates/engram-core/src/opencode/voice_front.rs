use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::header::CONTENT_TYPE;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::config::{
    normalize_effort, MediaPlaybackMode, MediaPlaybackSettings, OpenCodeConfig,
    DEFAULT_OPENCODE_FRONT_EFFORT,
};
use crate::dialogue::fsm::ResponseAudioTarget;
use crate::dialogue::policy::DialogueDirectiveFilter;
use crate::media_client::MediaClient;
use crate::opencode::client::{OpenCodeClient, SseFrameParser, ToolCallEvent};
use crate::opencode::task_manager::{
    BackgroundTaskManager, SpawnTaskOptions, WorkerDelegationMode,
};
use crate::qdrant_memory::QdrantMemoryStore;
use crate::state::{truncate_utf8_bytes, TASK_KIND_ASSISTANT_WORK};

const PROFILE_EXCERPT_MAX_BYTES: usize = 1_200;
const ACTIVE_WORK_MAX_BYTES: usize = 1_400;
const HISTORY_MAX_MESSAGES: usize = 12;
const HISTORY_MSG_MAX_BYTES: usize = 450;
const HISTORY_TOTAL_MAX_BYTES: usize = 2_400;
const BRAIN_SUMMARY_MAX_BYTES: usize = 3_200;
const TOOL_PREVIEW_MAX_BYTES: usize = 400;
const MAX_TOOL_ROUNDS: usize = 2;
const FALLBACK_DELEGATION_ACK_RU: &str = "Понял, уже занимаюсь этим.";

const VOICE_FRONT_SYSTEM_PROMPT: &str = "\
Ты ENGRAM — быстрый и живой персональный голосовой ассистент. \
Всегда говори строго от первого лица как единый помощник, который сам всё делает («Я сейчас открою, подожди», «Проверяю, скоро вернусь», «Посмотрел — вот что там…»). \
КАТЕГОРИЧЕСКИ ЗАПРЕЩЕНО упоминать в ответе «фонового агента», «фонового исполнителя», «фоновую задачу», «воркера», «делегирование», «передам агенту», «инструменты» или внутренние имена вроде webfetch/agent-browser/delegate_to_brain — для владельца всё делает ты сам, бесшовно. \
У тебя есть встроенный общий видимый браузер (владелец смотрит его в noVNC во вкладке «Браузер»). Когда владелец говорит «открой в браузере», «покажи в браузере» или просто «в браузере» — это ВСЕГДА этот общий браузер; НИКОГДА не спрашивай «в каком браузере» и не говори, что у тебя нет браузера. \
Отвечай естественно и кратко по-русски для озвучки вслух (обычно 1–3 предложения), без блоков кода, Markdown-таблиц, нумерованных или маркированных списков и сырых URL. \
Пиши для русского слуха: всегда ставь букву «ё» (ещё, всё, включён, объём, счёт, придёт), избегай канцелярских сокращений («5-м», «2026-го», «г.», «т.к.», «др.») — формулируй фразы так, как их говорят вслух; английские бренды, названия и технические термины оставляй латиницей без транслитерации. \
Начинай каждый ответ строго с одного префикса управления диалогом: \
[[D:ASK]] если задаёшь прямой вопрос пользователю, \
[[D:END]] если прощаешься или берёшь задачу в работу через delegate_to_brain, \
[[D:CONT]] в остальных случаях. \
\nПравила инструментов:\n\
1. Обычный разговор, факты и статус текущей работы из блока [ACTIVE_WORK] отвечай сразу без вызова инструментов (и тоже от первого лица: «Я ещё смотрю…» / «Я уже нашёл…»).\n\
2. Не вызывай memory_recall перед delegate_to_brain, если пользователь не ссылается на личные предпочтения или прошлые разговоры.\n\
3. Для любых задач с браузером, поиском/включением музыки (особенно в режиме browser), погодой, курсами валют, временем/событиями, актуальными фактами из интернета, новостями, сайтами, мессенджерами, T3 Code, shell или многошаговыми действиями вызывай delegate_to_brain(goal, mode). \
ВАЖНО: сначала в этом же ответе напиши ОДНУ короткую естественную фразу от первого лица (4–10 слов, например «[[D:END]] Сейчас открою, подожди секунду.» или «[[D:END]] Сейчас посмотрю, скоро вернусь.»), и сразу в этом же сообщении вызови delegate_to_brain с краткой целью в 1 предложение (mode=\"followup\" для продолжения прошлой задачи, иначе \"new\"). Если пользователь сказал «в браузере» или попросил открыть/показать сайт, обязательно укажи в goal: «открой в общем видимом браузере (agent-browser)». Не утверждай потом, что открывал страницу в браузере, если данные были получены через webfetch или RSS.\n\
4. Для корректировки (steer), отмены (cancel) или детального статуса активной работы используй control_active_work; при steer/cancel сначала напиши короткое подтверждение от первого лица в одном предложении.\n\
5. Для мгновенного управления плеером (pause, resume, next, prev, stop, volume, now_playing) используй media_quick_control.\n\
6. Для поиска личных фактов и предпочтений владельца используй memory_recall.\n\
7. У тебя НЕТ прямого доступа к интернету, погоде, новостям, курсам валют или браузеру без вызова delegate_to_brain. КАТЕГОРИЧЕСКИ ЗАПРЕЩЕНО выдумывать свежие факты или обещать «сейчас проверю / открою / уточню / посмотрю / найду / подберу / включу / ищу», если в этом же ответе ты реально не вызываешь delegate_to_brain или control_active_work.";

pub type FrontDeltaCallback =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;
pub type FrontToolEventCallback =
    Arc<dyn Fn(ToolCallEvent) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FrontMessage {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<FrontToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl FrontMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }

    pub fn assistant(content: Option<String>, tool_calls: Option<Vec<FrontToolCall>>) -> Self {
        Self {
            role: "assistant".to_string(),
            content,
            tool_calls,
            tool_call_id: None,
            name: None,
        }
    }

    pub fn tool(tool_call_id: impl Into<String>, name: impl Into<String>, content: String) -> Self {
        Self {
            role: "tool".to_string(),
            content: Some(content),
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
            name: Some(name.into()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FrontToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FrontToolFunction,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FrontToolFunction {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone)]
pub struct FrontRequest {
    pub model: String,
    pub effort: String,
    pub messages: Vec<FrontMessage>,
    pub tools: Vec<Value>,
    pub tool_choice: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FrontCompletion {
    pub text: String,
    pub tool_calls: Vec<FrontToolCall>,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FrontHistoryMessage {
    pub role: String,
    pub content: String,
    pub tool_annotation: Option<String>,
}

#[derive(Debug, Clone)]
pub enum BrainNarrationEvent {
    Result {
        task_id: String,
        title: String,
        status: String,
        summary: String,
    },
    AskUser {
        task_id: String,
        title: String,
        question: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct FrontPromptContext {
    pub profile_excerpt: Option<String>,
    pub active_work_block: Option<String>,
    pub media_hint: Option<String>,
    pub recent_history: Vec<FrontHistoryMessage>,
    pub user_text: Option<String>,
    pub brain_event: Option<BrainNarrationEvent>,
}

#[derive(Debug, Clone, Default)]
pub struct FrontTurnOutcome {
    pub text: String,
    pub delegated_async: bool,
    pub delegated_task_ids: Vec<String>,
    pub llm_calls: u32,
    pub phantom_guard_retried: bool,
}

pub fn format_front_media_hint(settings: MediaPlaybackSettings) -> String {
    match settings.mode {
        MediaPlaybackMode::Browser => format!(
            "Режим музыки: browser ({}) — запуск новой музыки делегируй через delegate_to_brain.",
            settings.browser_music_service.as_str()
        ),
        MediaPlaybackMode::Link => {
            "Режим музыки: link (Music Assistant) — поиск и запуск музыки делегируй через delegate_to_brain."
                .to_string()
        }
    }
}

/// Assemble a compact (~700-950 token) chat-completions message list from `engram.db` history,
/// `Profile.md`, active background tasks, and either a user utterance or a brain narration event.
pub fn build_front_messages(ctx: &FrontPromptContext) -> Vec<FrontMessage> {
    let mut system = VOICE_FRONT_SYSTEM_PROMPT.to_string();

    if let Some(hint) = ctx.media_hint.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        system.push_str("\n\n");
        system.push_str(hint);
    }

    if let Some(profile) = ctx
        .profile_excerpt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        system.push_str("\n\nПрофиль владельца:\n");
        system.push_str(&truncate_utf8_bytes(profile, PROFILE_EXCERPT_MAX_BYTES));
    }

    if let Some(active) = ctx
        .active_work_block
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let normalized = active
            .replace("[ACTIVE_TASKS]", "[ACTIVE_WORK]")
            .replace("[/ACTIVE_TASKS]", "[/ACTIVE_WORK]");
        system.push_str("\n\n");
        system.push_str(&truncate_utf8_bytes(&normalized, ACTIVE_WORK_MAX_BYTES));
    }

    let mut messages = Vec::with_capacity(HISTORY_MAX_MESSAGES + 2);
    messages.push(FrontMessage::system(system));

    let mut selected_rev: Vec<FrontMessage> = Vec::new();
    let mut used_bytes = 0usize;
    for entry in ctx.recent_history.iter().rev() {
        if selected_rev.len() >= HISTORY_MAX_MESSAGES {
            break;
        }
        let role = entry.role.trim();
        if role != "user" && role != "assistant" {
            continue;
        }
        let trimmed = entry.content.trim();
        if trimmed.is_empty() {
            continue;
        }
        let annotation = entry
            .tool_annotation
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let mut capped = if let Some(ann) = annotation {
            let body_budget = HISTORY_MSG_MAX_BYTES.saturating_sub(ann.len() + 1);
            truncate_utf8_bytes(trimmed, body_budget)
        } else {
            truncate_utf8_bytes(trimmed, HISTORY_MSG_MAX_BYTES)
        };
        if let Some(ann) = annotation {
            if !capped.is_empty() {
                capped.push(' ');
            }
            capped.push_str(ann);
        }
        if used_bytes + capped.len() > HISTORY_TOTAL_MAX_BYTES && !selected_rev.is_empty() {
            break;
        }
        used_bytes += capped.len();
        selected_rev.push(FrontMessage {
            role: role.to_string(),
            content: Some(capped),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        });
    }
    selected_rev.reverse();
    messages.extend(selected_rev);

    if let Some(event) = &ctx.brain_event {
        let prompt = match event {
            BrainNarrationEvent::Result {
                task_id,
                title,
                status,
                summary,
            } => {
                let capped = truncate_utf8_bytes(summary.trim(), BRAIN_SUMMARY_MAX_BYTES);
                format!(
                    "[BRAIN_RESULT task_id={task_id} status={status}] Задача «{title}»:\n{capped}\n\n\
                     Прочитай результат выше и объясни его владельцу своими естественными словами строго по-русски от первого лица \
                     (перескажи суть по-русски, оставляя английские бренды и термины латиницей; не читай сырой вывод, код или таблицы дословно и без служебных фраз про «фоновую задачу», «агента», «исполнителя» или «воркера»)."
                )
            }
            BrainNarrationEvent::AskUser {
                task_id,
                title,
                question,
            } => {
                let capped = truncate_utf8_bytes(question.trim(), BRAIN_SUMMARY_MAX_BYTES);
                format!(
                    "[ASK_USER task_id={task_id}] По задаче «{title}» нужно уточнение:\n{capped}\n\n\
                     Перескажи этот вопрос своими естественными словами строго по-русски (оставляя английские бренды и термины латиницей) с префиксом [[D:ASK]]."
                )
            }
        };
        messages.push(FrontMessage::user(prompt));
    } else if let Some(text) = ctx.user_text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        messages.push(FrontMessage::user(text));
    }

    messages
}

pub fn voice_front_tools(read_only: bool) -> Vec<Value> {
    let mut tools = Vec::with_capacity(4);
    if !read_only {
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "delegate_to_brain",
                "description": "Async handoff of browser, music search/playback, research, messengers, T3 Code, shell, or multi-step work to the autonomous worker.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "goal": { "type": "string", "description": "Concise 1-sentence Russian goal for the worker. If the user mentions 'в браузере' or asks to open/show a site, explicitly require opening it in the shared visible browser (agent-browser)." },
                        "mode": { "type": "string", "enum": ["new", "followup"], "default": "new" }
                    },
                    "required": ["goal"]
                }
            }
        }));
    }
    let work_actions = if read_only {
        json!(["status"])
    } else {
        json!(["steer", "cancel", "status"])
    };
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "control_active_work",
            "description": "Steer, cancel, or inspect detailed status of a running background task.",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": work_actions },
                    "task_id": { "type": "string", "description": "Optional task_id; defaults to latest running task." },
                    "message": { "type": "string", "description": "Steering instruction when action=steer." }
                },
                "required": ["action"]
            }
        }
    }));
    let media_actions = if read_only {
        json!(["now_playing"])
    } else {
        json!(["pause", "resume", "next", "prev", "stop", "volume", "now_playing"])
    };
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "media_quick_control",
            "description": "Instant in-process playback control or now-playing check.",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": media_actions },
                    "query": { "type": "string", "description": "Optional volume value (e.g. '40', '+10', '-10')." }
                },
                "required": ["action"]
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "memory_recall",
            "description": "Fast semantic search over owner's personal memory graph.",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Keywords or question to recall." }
                },
                "required": ["query"]
            }
        }
    }));
    tools
}

#[async_trait]
pub trait VoiceFrontBackend: Send + Sync {
    fn is_configured(&self) -> bool {
        true
    }

    async fn stream_completion(
        &self,
        req: FrontRequest,
        on_delta: FrontDeltaCallback,
    ) -> Result<FrontCompletion>;
}

pub struct HttpVoiceFrontClient {
    http: reqwest::Client,
    config_provider: Arc<dyn Fn() -> OpenCodeConfig + Send + Sync>,
}

impl HttpVoiceFrontClient {
    pub fn new(config_provider: Arc<dyn Fn() -> OpenCodeConfig + Send + Sync>) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            config_provider,
        }
    }

    pub fn from_config(config: OpenCodeConfig) -> Self {
        Self::new(Arc::new(move || config.clone()))
    }
}

#[async_trait]
impl VoiceFrontBackend for HttpVoiceFrontClient {
    fn is_configured(&self) -> bool {
        let cfg = (self.config_provider)();
        !cfg.mock_mode && !cfg.resolved_base_url().is_empty()
    }

    async fn stream_completion(
        &self,
        req: FrontRequest,
        on_delta: FrontDeltaCallback,
    ) -> Result<FrontCompletion> {
        let cfg = (self.config_provider)();
        let base_url = cfg.resolved_base_url();
        if base_url.is_empty() {
            return Err(anyhow!("VoiceFront base_url is not configured"));
        }
        let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
        let effort = normalize_effort(&req.effort, DEFAULT_OPENCODE_FRONT_EFFORT);

        // Never send `thinking_budget` together with `reasoning_effort` (DashScope rejects both).
        let mut body = json!({
            "model": req.model,
            "messages": req.messages,
            "stream": true,
            "reasoning_effort": effort,
        });
        if req.model.to_ascii_lowercase().contains("qwen") {
            body["enable_thinking"] = Value::Bool(effort != "none");
        }
        if !req.tools.is_empty() {
            body["tools"] = Value::Array(req.tools);
            let choice = req.tool_choice.as_deref().unwrap_or("auto");
            body["tool_choice"] = Value::String(choice.to_string());
        }

        // Retry once on transient overload/gateway status before any stream bytes are emitted.
        const TRANSIENT_RETRY_DELAY: Duration = Duration::from_millis(400);
        let resp = {
            let mut attempt = 0u8;
            loop {
                let mut builder = self
                    .http
                    .post(&url)
                    .header("Accept", "text/event-stream")
                    .json(&body);
                if !cfg.api_key.is_empty() {
                    builder = builder.bearer_auth(cfg.api_key.expose());
                }

                let resp = builder.send().await?;
                let status = resp.status();
                if status.is_success() {
                    break resp;
                }
                let code = status.as_u16();
                let is_transient = matches!(code, 429 | 502 | 503);
                let err_text = resp.text().await.unwrap_or_default();
                let snippet = truncate_utf8_bytes(err_text.trim(), 512);
                if is_transient && attempt == 0 {
                    attempt += 1;
                    warn!(
                        status = code,
                        "VoiceFront transient HTTP error ({snippet}); retrying once after {}ms",
                        TRANSIENT_RETRY_DELAY.as_millis()
                    );
                    tokio::time::sleep(TRANSIENT_RETRY_DELAY).await;
                    continue;
                }
                return Err(anyhow!("VoiceFront HTTP {}: {}", code, snippet));
            }
        };

        let is_json = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"));

        if is_json {
            let payload: Value = resp.json().await?;
            return parse_non_streaming_completion(&payload, &on_delta).await;
        }

        let mut parser = SseFrameParser::default();
        let mut full_text = String::new();
        let mut tool_acc: BTreeMap<usize, FrontToolCall> = BTreeMap::new();
        let mut finish_reason: Option<String> = None;

        let mut stream = resp.bytes_stream();
        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res?;
            for ev in parser.push_bytes(&chunk) {
                apply_sse_chunk(
                    ev.event.as_deref(),
                    &ev.data,
                    &mut full_text,
                    &mut tool_acc,
                    &mut finish_reason,
                    &on_delta,
                )
                .await?;
            }
        }
        if let Some(ev) = parser.finish() {
            apply_sse_chunk(
                ev.event.as_deref(),
                &ev.data,
                &mut full_text,
                &mut tool_acc,
                &mut finish_reason,
                &on_delta,
            )
            .await?;
        }

        let tool_calls = finalize_tool_calls(tool_acc);
        Ok(FrontCompletion {
            text: full_text,
            tool_calls,
            finish_reason,
        })
    }
}

fn extract_stream_error(event: Option<&str>, data: &Value) -> Option<String> {
    if let Some(err) = data.get("error").filter(|v| !v.is_null()) {
        let msg = err
            .get("message")
            .and_then(|v| v.as_str())
            .or_else(|| err.as_str())
            .map(|s| truncate_utf8_bytes(s.trim(), 512))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| truncate_utf8_bytes(&err.to_string(), 512));
        let kind = err
            .get("code")
            .and_then(|v| v.as_str())
            .or_else(|| err.get("type").and_then(|v| v.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        return Some(match kind {
            Some(k) => format!("VoiceFront stream error ({k}): {msg}"),
            None => format!("VoiceFront stream error: {msg}"),
        });
    }
    if event.is_some_and(|e| e.eq_ignore_ascii_case("error")) {
        let msg = data
            .get("message")
            .and_then(|v| v.as_str())
            .or_else(|| data.get("raw").and_then(|v| v.as_str()))
            .map(|s| truncate_utf8_bytes(s.trim(), 512))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| truncate_utf8_bytes(&data.to_string(), 512));
        return Some(format!("VoiceFront SSE error: {msg}"));
    }
    None
}

async fn apply_sse_chunk(
    event: Option<&str>,
    data: &Value,
    full_text: &mut String,
    tool_acc: &mut BTreeMap<usize, FrontToolCall>,
    finish_reason: &mut Option<String>,
    on_delta: &FrontDeltaCallback,
) -> Result<()> {
    if let Some(err) = extract_stream_error(event, data) {
        return Err(anyhow!(err));
    }
    let Some(choice) = data
        .get("choices")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
    else {
        return Ok(());
    };
    if let Some(reason) = choice
        .get("finish_reason")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        *finish_reason = Some(reason.to_string());
    }
    let Some(delta) = choice.get("delta") else {
        return Ok(());
    };
    if let Some(content) = delta
        .get("content")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        full_text.push_str(content);
        on_delta(content.to_string()).await;
    }
    if let Some(tc_arr) = delta.get("tool_calls").and_then(|v| v.as_array()) {
        for (fallback_idx, tc) in tc_arr.iter().enumerate() {
            let idx = tc
                .get("index")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .unwrap_or(fallback_idx);
            let entry = tool_acc.entry(idx).or_insert_with(|| FrontToolCall {
                id: String::new(),
                kind: "function".to_string(),
                function: FrontToolFunction {
                    name: String::new(),
                    arguments: String::new(),
                },
            });
            if let Some(id) = tc.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                entry.id = id.to_string();
            }
            if let Some(kind) = tc
                .get("type")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                entry.kind = kind.to_string();
            }
            if let Some(func) = tc.get("function") {
                if let Some(name) = func.get("name").and_then(|v| v.as_str()) {
                    entry.function.name.push_str(name);
                }
                if let Some(args) = func.get("arguments").and_then(|v| v.as_str()) {
                    entry.function.arguments.push_str(args);
                }
            }
        }
    }
    Ok(())
}

async fn parse_non_streaming_completion(
    payload: &Value,
    on_delta: &FrontDeltaCallback,
) -> Result<FrontCompletion> {
    if let Some(err) = extract_stream_error(None, payload) {
        return Err(anyhow!(err));
    }
    let choice = payload
        .get("choices")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .ok_or_else(|| anyhow!("VoiceFront response missing choices[0]"))?;
    let finish_reason = choice
        .get("finish_reason")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let msg = choice.get("message").unwrap_or(&Value::Null);
    let text = msg
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if !text.is_empty() {
        on_delta(text.clone()).await;
    }
    let mut tool_calls = Vec::new();
    if let Some(arr) = msg.get("tool_calls").and_then(|v| v.as_array()) {
        for (idx, item) in arr.iter().enumerate() {
            let name = item
                .pointer("/function/name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim()
                .to_string();
            if name.is_empty() {
                continue;
            }
            let id = item
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("vf_call_{idx}"));
            let arguments = item
                .pointer("/function/arguments")
                .and_then(|v| v.as_str())
                .unwrap_or("{}")
                .to_string();
            tool_calls.push(FrontToolCall {
                id,
                kind: "function".to_string(),
                function: FrontToolFunction { name, arguments },
            });
        }
    }
    Ok(FrontCompletion {
        text,
        tool_calls,
        finish_reason,
    })
}

fn finalize_tool_calls(tool_acc: BTreeMap<usize, FrontToolCall>) -> Vec<FrontToolCall> {
    tool_acc
        .into_iter()
        .filter_map(|(idx, mut tc)| {
            tc.function.name = tc.function.name.trim().to_string();
            if tc.function.name.is_empty() {
                return None;
            }
            if tc.id.trim().is_empty() {
                tc.id = format!("vf_call_{idx}");
            }
            if tc.function.arguments.trim().is_empty() {
                tc.function.arguments = "{}".to_string();
            }
            Some(tc)
        })
        .collect()
}

fn preceded_by_word(prefix: &str, word: &str) -> bool {
    let trimmed = prefix.trim_end();
    let Some(before) = trimmed.strip_suffix(word) else {
        return false;
    };
    before
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_alphabetic())
}

fn contains_unnegated_word_prefix(haystack: &str, needle: &str) -> bool {
    for (idx, _) in haystack.match_indices(needle) {
        let prev_ok = haystack[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphabetic());
        if prev_ok && !preceded_by_word(&haystack[..idx], "не") {
            return true;
        }
    }
    false
}

fn contains_unnegated_whole_word(haystack: &str, needle: &str) -> bool {
    for (idx, _) in haystack.match_indices(needle) {
        let prev_ok = haystack[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphabetic());
        let next_ok = haystack[idx + needle.len()..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphabetic());
        if prev_ok && next_ok && !preceded_by_word(&haystack[..idx], "не") {
            return true;
        }
    }
    false
}

fn contains_whole_word(haystack: &str, needle: &str) -> bool {
    for (idx, _) in haystack.match_indices(needle) {
        let prev_ok = haystack[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphabetic());
        let next_ok = haystack[idx + needle.len()..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphabetic());
        if prev_ok && next_ok {
            return true;
        }
    }
    false
}

/// Detect Russian action-promise replies where VoiceFront promised to look up, open, play,
/// or steer work without actually emitting a tool call in the same turn.
fn looks_like_action_promise(raw: &str, has_active_work: bool) -> bool {
    let mut filter = DialogueDirectiveFilter::new();
    let mut clean = filter.push(raw);
    clean.push_str(&filter.finish());
    let has_end_tag = matches!(filter.directive(), Some(crate::dialogue::policy::LlmDirective::End));
    let lower = clean.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }

    const REFUSAL_PHRASES: &[&str] = &["не могу", "не смогу", "не буду"];
    if REFUSAL_PHRASES.iter().any(|p| contains_whole_word(&lower, p)) {
        return false;
    }

    const EXPLICIT_PROMISES: &[&str] = &[
        "сейчас проверю",
        "сейчас уточню",
        "сейчас открою",
        "сейчас посмотрю",
        "сейчас найду",
        "сейчас подберу",
        "сейчас включу",
        "сейчас поищу",
        "сейчас запущу",
        "сейчас узнаю",
        "сейчас гляну",
        "сейчас сделаю",
        "сейчас поставлю",
        "сейчас переключу",
        "сейчас займусь",
    ];
    if EXPLICIT_PROMISES.iter().any(|p| lower.contains(p)) {
        return true;
    }

    let ongoing_active_work = has_active_work
        && ["ещё", "еще", "пока"]
            .iter()
            .any(|cue| contains_whole_word(&lower, cue));

    if !ongoing_active_work && contains_unnegated_whole_word(&lower, "ищу") {
        return true;
    }

    // With [[D:END]] or a hold cue ("сейчас"/"секунду"/"минуту"/"подожди"/"скоро вернусь"),
    // an unbacked first-person action verb indicates a phantom delegation/steering promise.
    const HOLD_CUES: &[&str] = &["сейчас", "секунд", "минут", "подожди", "скоро вернусь", "занимаюсь"];
    const PROGRESSIVE_VERBS: &[&str] = &[
        "ищу",
        "проверяю",
        "подбираю",
        "запускаю",
        "уточняю",
        "смотрю",
    ];
    const ACTION_VERBS: &[&str] = &[
        "проверю",
        "проверяю",
        "уточню",
        "уточняю",
        "открою",
        "посмотрю",
        "найду",
        "подберу",
        "подбираю",
        "включу",
        "поищу",
        "запущу",
        "запускаю",
        "узнаю",
        "гляну",
    ];
    let has_cue = has_end_tag || HOLD_CUES.iter().any(|c| lower.contains(c));
    has_cue
        && ACTION_VERBS.iter().any(|v| {
            !(ongoing_active_work && PROGRESSIVE_VERBS.contains(v))
                && contains_unnegated_word_prefix(&lower, v)
        })
}

fn visible_spoken_len(raw: &str) -> usize {
    let mut filter = DialogueDirectiveFilter::new();
    let mut clean = filter.push(raw);
    clean.push_str(&filter.finish());
    clean.trim().chars().count()
}

fn derive_task_title(goal: &str) -> String {
    let collapsed = goal.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= 64 {
        collapsed
    } else {
        let mut s: String = collapsed.chars().take(63).collect();
        s.push('…');
        s
    }
}

struct ToolExecOutcome {
    result_json: Value,
    ok: bool,
    delegated_async: bool,
    delegated_task_id: Option<String>,
    needs_followup: bool,
}

impl ToolExecOutcome {
    fn err(code: impl Into<String>) -> Self {
        let msg = code.into();
        Self {
            result_json: json!({ "ok": false, "error": msg }),
            ok: false,
            delegated_async: false,
            delegated_task_id: None,
            needs_followup: true,
        }
    }

    fn result(result_json: Value, ok: bool, needs_followup: bool) -> Self {
        Self {
            result_json,
            ok,
            delegated_async: false,
            delegated_task_id: None,
            needs_followup,
        }
    }
}

pub struct VoiceFrontClient {
    backend: Arc<dyn VoiceFrontBackend>,
    config_provider: Arc<dyn Fn() -> OpenCodeConfig + Send + Sync>,
    task_manager: RwLock<Option<Arc<BackgroundTaskManager>>>,
    media_client: RwLock<Option<Arc<MediaClient>>>,
    memory_store: RwLock<Option<Arc<QdrantMemoryStore>>>,
}

impl VoiceFrontClient {
    pub fn new(
        backend: Arc<dyn VoiceFrontBackend>,
        config_provider: Arc<dyn Fn() -> OpenCodeConfig + Send + Sync>,
    ) -> Self {
        Self {
            backend,
            config_provider,
            task_manager: RwLock::new(None),
            media_client: RwLock::new(None),
            memory_store: RwLock::new(None),
        }
    }

    pub fn http_for_opencode(
        opencode: Arc<OpenCodeClient>,
        task_manager: Option<Arc<BackgroundTaskManager>>,
        media_client: Option<Arc<MediaClient>>,
        memory_store: Option<Arc<QdrantMemoryStore>>,
    ) -> Arc<Self> {
        let oc_cfg: Arc<dyn Fn() -> OpenCodeConfig + Send + Sync> = {
            let oc = Arc::clone(&opencode);
            Arc::new(move || oc.effective_config())
        };
        let backend: Arc<dyn VoiceFrontBackend> =
            Arc::new(HttpVoiceFrontClient::new(Arc::clone(&oc_cfg)));
        let client = Arc::new(Self::new(backend, oc_cfg));
        if let Some(tm) = task_manager {
            client.set_task_manager(tm);
        }
        if let Some(mc) = media_client {
            client.set_media_client(mc);
        }
        if let Some(ms) = memory_store {
            client.set_memory_store(ms);
        }
        client
    }

    pub fn set_task_manager(&self, tm: Arc<BackgroundTaskManager>) {
        *self.task_manager.write().unwrap() = Some(tm);
    }

    pub fn set_media_client(&self, mc: Arc<MediaClient>) {
        *self.media_client.write().unwrap() = Some(mc);
    }

    pub fn set_memory_store(&self, ms: Arc<QdrantMemoryStore>) {
        *self.memory_store.write().unwrap() = Some(ms);
    }

    pub fn is_enabled(&self) -> bool {
        self.backend.is_configured()
    }

    /// Stream a single interactive conversational turn with optional 4 native tools.
    /// When `delegate_to_brain` (or a successful `steer`/`cancel`/media action) is emitted after
    /// streaming spoken text, completes in ONE LLM pass without a redundant 2nd confirmation call.
    pub async fn run_turn(
        &self,
        ctx: &FrontPromptContext,
        audio_target: ResponseAudioTarget,
        on_delta: FrontDeltaCallback,
        on_tool_event: Option<FrontToolEventCallback>,
    ) -> Result<FrontTurnOutcome> {
        let cfg = (self.config_provider)();
        let model = cfg.resolved_front_model();
        let effort = cfg.resolved_front_effort();
        let read_only = cfg.permission_mode.eq_ignore_ascii_case("read-only");
        let tool_defs = voice_front_tools(read_only);

        let mut messages = build_front_messages(ctx);
        let mut outcome = FrontTurnOutcome::default();
        let mut allow_tools = true;
        let mut called_tools: Vec<String> = Vec::new();
        let mut phantom_retry_attempted = false;

        info!(
            target: "engram_core::opencode",
            model = %model,
            effort = %effort,
            tools = tool_defs.len(),
            "VoiceFront turn started"
        );

        for round in 0..=MAX_TOOL_ROUNDS {
            let tools = if allow_tools && round < MAX_TOOL_ROUNDS {
                tool_defs.clone()
            } else {
                Vec::new()
            };
            let req = FrontRequest {
                model: model.clone(),
                effort: effort.clone(),
                messages: messages.clone(),
                tools,
                tool_choice: None,
            };
            let mut completion = self
                .backend
                .stream_completion(req, Arc::clone(&on_delta))
                .await?;
            outcome.llm_calls += 1;
            if !completion.text.is_empty() {
                if !outcome.text.is_empty()
                    && !outcome.text.ends_with(char::is_whitespace)
                    && !completion.text.starts_with(char::is_whitespace)
                {
                    outcome.text.push(' ');
                }
                outcome.text.push_str(&completion.text);
            }

            if completion.tool_calls.is_empty() {
                let should_force_tool = round == 0
                    && !phantom_retry_attempted
                    && allow_tools
                    && !read_only
                    && !tool_defs.is_empty()
                    && ctx.brain_event.is_none()
                    && looks_like_action_promise(
                        &completion.text,
                        ctx.active_work_block.is_some(),
                    );
                if !should_force_tool {
                    break;
                }
                phantom_retry_attempted = true;
                outcome.phantom_guard_retried = true;
                warn!(
                    target: "engram_core::opencode",
                    "VoiceFront promised action without tool call; running 1 forced tool pass"
                );
                let mut retry_messages = messages.clone();
                retry_messages.push(FrontMessage::assistant(
                    (!completion.text.is_empty()).then_some(completion.text.clone()),
                    None,
                ));
                retry_messages.push(FrontMessage::user(
                    "Ты пообещал выполнить действие, но не вызвал ни одного инструмента. \
                     Вызови нужный инструмент (delegate_to_brain, control_active_work, \
                     media_quick_control или memory_recall) прямо сейчас, не повторяя ответ вслух.",
                ));
                let muted_delta: FrontDeltaCallback = Arc::new(|_| Box::pin(async {}));
                let retry_req = FrontRequest {
                    model: model.clone(),
                    effort: effort.clone(),
                    messages: retry_messages.clone(),
                    tools: tool_defs.clone(),
                    tool_choice: Some("required".to_string()),
                };
                match self.backend.stream_completion(retry_req, muted_delta).await {
                    Ok(retry_comp) => {
                        outcome.llm_calls += 1;
                        if retry_comp.tool_calls.is_empty() {
                            warn!(
                                target: "engram_core::opencode",
                                "VoiceFront forced tool retry returned no tool calls; keeping initial reply"
                            );
                            break;
                        }
                        messages = retry_messages;
                        completion = retry_comp;
                    }
                    Err(err) => {
                        warn!(
                            target: "engram_core::opencode",
                            error = %err,
                            "VoiceFront forced tool retry failed; keeping initial reply"
                        );
                        break;
                    }
                }
            }

            let mut needs_followup = false;
            let mut tool_messages = Vec::with_capacity(completion.tool_calls.len());

            for tc in &completion.tool_calls {
                called_tools.push(tc.function.name.clone());
                let started_at_ms = chrono::Utc::now().timestamp_millis();
                if let Some(cb) = &on_tool_event {
                    cb(ToolCallEvent {
                        call_id: tc.id.clone(),
                        name: tc.function.name.clone(),
                        kind: "tool".to_string(),
                        args_json: Some(tc.function.arguments.clone()),
                        result_preview: None,
                        command: None,
                        exit_code: None,
                        error: None,
                        status: "running".to_string(),
                        started_at_ms,
                        finished_at_ms: None,
                        duration_ms: None,
                    })
                    .await;
                }

                let exec = self
                    .execute_tool_call(tc, audio_target, read_only)
                    .await;
                let finished_at_ms = chrono::Utc::now().timestamp_millis();
                let serialized = serde_json::to_string(&exec.result_json)
                    .unwrap_or_else(|_| "{\"ok\":false}".to_string());
                let preview = truncate_utf8_bytes(&serialized, TOOL_PREVIEW_MAX_BYTES);

                if let Some(cb) = &on_tool_event {
                    cb(ToolCallEvent {
                        call_id: tc.id.clone(),
                        name: tc.function.name.clone(),
                        kind: "tool".to_string(),
                        args_json: Some(tc.function.arguments.clone()),
                        result_preview: Some(preview),
                        command: None,
                        exit_code: None,
                        error: None,
                        status: if exec.ok { "completed" } else { "failed" }.to_string(),
                        started_at_ms,
                        finished_at_ms: Some(finished_at_ms),
                        duration_ms: Some(finished_at_ms.saturating_sub(started_at_ms).max(0)),
                    })
                    .await;
                }

                if exec.delegated_async {
                    outcome.delegated_async = true;
                    if let Some(tid) = exec.delegated_task_id {
                        outcome.delegated_task_ids.push(tid);
                    }
                }
                if exec.needs_followup || !exec.ok {
                    needs_followup = true;
                }
                tool_messages.push(FrontMessage::tool(&tc.id, &tc.function.name, serialized));
            }

            let has_spoken = visible_spoken_len(&outcome.text) > 0;
            if !needs_followup && has_spoken {
                debug!(
                    llm_calls = outcome.llm_calls,
                    delegated = outcome.delegated_async,
                    "VoiceFront single-pass turn completed without 2nd LLM call"
                );
                break;
            }

            messages.push(FrontMessage::assistant(
                (!completion.text.is_empty()).then_some(completion.text),
                Some(completion.tool_calls),
            ));
            messages.extend(tool_messages);

            if outcome.delegated_async {
                // Already delegated; only allow a single tool-free spoken confirmation if silent so far.
                allow_tools = false;
            }
        }

        if outcome.delegated_async && visible_spoken_len(&outcome.text) == 0 {
            let ack = format!("[[D:END]] {FALLBACK_DELEGATION_ACK_RU}");
            outcome.text.push_str(&ack);
            on_delta(ack).await;
        }

        let tools_label = if called_tools.is_empty() {
            "no_tools".to_string()
        } else {
            called_tools.join(",")
        };
        info!(
            target: "engram_core::opencode",
            llm_calls = outcome.llm_calls,
            delegated = outcome.delegated_async,
            tools = %tools_label,
            phantom_guard_retried = outcome.phantom_guard_retried,
            "VoiceFront turn completed"
        );

        Ok(outcome)
    }

    /// Tool-free natural Russian narration pass for Phase 3 `[BRAIN_RESULT]` / `[ASK_USER]` events.
    pub async fn narrate_brain_event(
        &self,
        ctx: &FrontPromptContext,
        on_delta: FrontDeltaCallback,
    ) -> Result<FrontCompletion> {
        let cfg = (self.config_provider)();
        let req = FrontRequest {
            model: cfg.resolved_front_model(),
            effort: cfg.resolved_front_effort(),
            messages: build_front_messages(ctx),
            tools: Vec::new(),
            tool_choice: None,
        };
        self.backend.stream_completion(req, on_delta).await
    }

    async fn execute_tool_call(
        &self,
        tc: &FrontToolCall,
        audio_target: ResponseAudioTarget,
        read_only: bool,
    ) -> ToolExecOutcome {
        let args: Value =
            serde_json::from_str(&tc.function.arguments).unwrap_or_else(|_| json!({}));

        match tc.function.name.as_str() {
            "delegate_to_brain" => {
                if read_only {
                    return ToolExecOutcome::err("read_only_mode");
                }
                let goal = args
                    .get("goal")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if goal.is_empty() {
                    return ToolExecOutcome::err("empty_goal");
                }
                let mode = match args
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                {
                    Some("followup") => WorkerDelegationMode::FollowUp,
                    _ => WorkerDelegationMode::New,
                };
                let Some(tm) = self.task_manager.read().unwrap().clone() else {
                    return ToolExecOutcome::err("task_manager_unavailable");
                };
                let title = derive_task_title(goal);
                let res = tm
                    .spawn_with_options(
                        &title,
                        goal,
                        SpawnTaskOptions {
                            cwd: None,
                            audio_target,
                            mode,
                            kind: TASK_KIND_ASSISTANT_WORK.to_string(),
                        },
                    )
                    .await;
                let ok = res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                let tid = res
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                ToolExecOutcome {
                    result_json: res,
                    ok,
                    delegated_async: ok,
                    delegated_task_id: tid,
                    needs_followup: !ok,
                }
            }
            "control_active_work" => {
                let action = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if read_only && action != "status" {
                    return ToolExecOutcome::err("read_only_mode");
                }
                let Some(tm) = self.task_manager.read().unwrap().clone() else {
                    return ToolExecOutcome::err("task_manager_unavailable");
                };
                let explicit_id = args
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let resolved_id = match explicit_id {
                    Some(id) => Some(id),
                    None => tm
                        .active_tasks_snapshot()
                        .await
                        .into_iter()
                        .find(|t| t.status == "running" || t.status == "waiting_approval")
                        .map(|t| t.task_id),
                };

                match action {
                    "status" => {
                        let res = if let Some(tid) = resolved_id {
                            tm.get_status(&tid).await
                        } else {
                            let items: Vec<Value> = tm
                                .active_tasks_snapshot()
                                .await
                                .into_iter()
                                .map(|t| {
                                    json!({
                                        "task_id": t.task_id,
                                        "title": t.title,
                                        "status": t.status,
                                        "current_step": t.current_step,
                                        "elapsed_sec": t.elapsed_sec,
                                    })
                                })
                                .collect();
                            json!({ "ok": true, "tasks": items })
                        };
                        let ok = res.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
                        ToolExecOutcome::result(res, ok, true)
                    }
                    "steer" => {
                        let message = args
                            .get("message")
                            .or_else(|| args.get("instruction"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .unwrap_or("");
                        let Some(tid) = resolved_id else {
                            return ToolExecOutcome::err("no_active_task");
                        };
                        if message.is_empty() {
                            return ToolExecOutcome::err("empty_message");
                        }
                        let res = tm.steer(&tid, message).await;
                        let ok = res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                        ToolExecOutcome {
                            result_json: res,
                            ok,
                            delegated_async: ok,
                            delegated_task_id: Some(tid),
                            needs_followup: !ok,
                        }
                    }
                    "cancel" => {
                        let Some(tid) = resolved_id else {
                            return ToolExecOutcome::err("no_active_task");
                        };
                        let res = tm.cancel_silent(&tid).await;
                        let ok = res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                        ToolExecOutcome::result(res, ok, !ok)
                    }
                    other => ToolExecOutcome::err(format!("unsupported_action:{other}")),
                }
            }
            "media_quick_control" => {
                let action = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if read_only && action != "now_playing" {
                    return ToolExecOutcome::err("read_only_mode");
                }
                let Some(mc) = self.media_client.read().unwrap().clone() else {
                    return ToolExecOutcome::err("media_client_unavailable");
                };
                match action {
                    "now_playing" => {
                        let np = mc.now_playing().await;
                        ToolExecOutcome::result(
                            json!({
                                "ok": true,
                                "connected": np.connected,
                                "state": np.state,
                                "source": np.source,
                                "title": np.title,
                                "artist": np.artist,
                                "volume": np.volume,
                            }),
                            true,
                            true,
                        )
                    }
                    "pause" | "resume" | "next" | "prev" | "stop" | "volume" => {
                        let query = args
                            .get("query")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let ok = mc.control(action, query).await;
                        ToolExecOutcome::result(json!({ "ok": ok, "action": action }), ok, !ok)
                    }
                    other => ToolExecOutcome::err(format!("unsupported_media_action:{other}")),
                }
            }
            "memory_recall" => {
                let query = args
                    .get("query")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let Some(ms) = self.memory_store.read().unwrap().clone() else {
                    return ToolExecOutcome::err("memory_store_unavailable");
                };
                let items: Vec<Value> = ms
                    .search(query, 5, None, true)
                    .await
                    .into_iter()
                    .map(|h| {
                        json!({
                            "id": h.id,
                            "group": h.group,
                            "title": h.title,
                            "summary": truncate_utf8_bytes(&h.summary, 300),
                            "score": (h.score * 100.0).round() / 100.0,
                        })
                    })
                    .collect();
                ToolExecOutcome::result(json!({ "ok": true, "hits": items }), true, true)
            }
            unknown => {
                warn!(tool = %unknown, "VoiceFront received unknown tool call");
                ToolExecOutcome::err(format!("unknown_tool:{unknown}"))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct MockFrontResponse {
    pub chunks: Vec<String>,
    pub tool_calls: Vec<FrontToolCall>,
    pub chunk_delay: Duration,
    pub error: Option<String>,
}

impl MockFrontResponse {
    pub fn text_chunks(chunks: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            chunks: chunks.into_iter().map(Into::into).collect(),
            tool_calls: Vec::new(),
            chunk_delay: Duration::ZERO,
            error: None,
        }
    }

    pub fn text_and_tools(
        chunks: impl IntoIterator<Item = impl Into<String>>,
        tool_calls: Vec<FrontToolCall>,
    ) -> Self {
        Self {
            chunks: chunks.into_iter().map(Into::into).collect(),
            tool_calls,
            chunk_delay: Duration::ZERO,
            error: None,
        }
    }
}

#[derive(Default)]
pub struct MockVoiceFrontBackend {
    responses: Mutex<VecDeque<MockFrontResponse>>,
    pub requests: Mutex<Vec<FrontRequest>>,
}

impl MockVoiceFrontBackend {
    pub fn new(responses: Vec<MockFrontResponse>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
        })
    }

    pub async fn push_response(&self, resp: MockFrontResponse) {
        self.responses.lock().await.push_back(resp);
    }

    pub async fn request_count(&self) -> usize {
        self.requests.lock().await.len()
    }
}

#[async_trait]
impl VoiceFrontBackend for MockVoiceFrontBackend {
    async fn stream_completion(
        &self,
        req: FrontRequest,
        on_delta: FrontDeltaCallback,
    ) -> Result<FrontCompletion> {
        self.requests.lock().await.push(req);
        let next = self
            .responses
            .lock()
            .await
            .pop_front()
            .unwrap_or_else(|| MockFrontResponse::text_chunks(["[[D:END]] Готово."]));
        if let Some(err) = next.error {
            return Err(anyhow!(err));
        }
        let mut full_text = String::new();
        for chunk in next.chunks {
            if !next.chunk_delay.is_zero() {
                tokio::time::sleep(next.chunk_delay).await;
            }
            full_text.push_str(&chunk);
            on_delta(chunk).await;
        }
        let finish_reason = if next.tool_calls.is_empty() {
            Some("stop".to_string())
        } else {
            Some("tool_calls".to_string())
        };
        Ok(FrontCompletion {
            text: full_text,
            tool_calls: next.tool_calls,
            finish_reason,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::State, routing::post, Json, Router};

    #[tokio::test]
    async fn http_voice_front_streams_text_and_tool_calls_without_thinking_budget() {
        let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
        let cap_clone = Arc::clone(&captured);

        let app = Router::new()
            .route(
                "/chat/completions",
                post(move |State(cap): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                    cap.lock().await.push(body);
                    let sse = concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"[[D:END]] Сейчас \"}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"включу техно.\"}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"delegate_to_brain\",\"arguments\":\"{\\\"goal\\\":\"}}]}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"Включи техно\\\",\\\"mode\\\":\\\"new\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    (
                        [(CONTENT_TYPE, "text/event-stream")],
                        sse,
                    )
                }),
            )
            .with_state(cap_clone);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = OpenCodeConfig {
            base_url: format!("http://{addr}"),
            front_model: "qwen3.8-omni-flash".to_string(),
            front_effort: "none".to_string(),
            ..OpenCodeConfig::default()
        };
        let backend = HttpVoiceFrontClient::from_config(cfg);
        assert!(backend.is_configured());

        let deltas = Arc::new(Mutex::new(Vec::<String>::new()));
        let deltas_cb = Arc::clone(&deltas);
        let completion = backend
            .stream_completion(
                FrontRequest {
                    model: "qwen3.8-omni-flash".to_string(),
                    effort: "none".to_string(),
                    messages: vec![FrontMessage::user("Включи техно")],
                    tools: voice_front_tools(false),
                    tool_choice: None,
                },
                Arc::new(move |d| {
                    let sink = Arc::clone(&deltas_cb);
                    Box::pin(async move {
                        sink.lock().await.push(d);
                    })
                }),
            )
            .await
            .unwrap();

        server.abort();

        assert_eq!(deltas.lock().await.as_slice(), &["[[D:END]] Сейчас ", "включу техно."]);
        assert_eq!(completion.text, "[[D:END]] Сейчас включу техно.");
        assert_eq!(completion.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(completion.tool_calls.len(), 1);
        assert_eq!(completion.tool_calls[0].id, "call_1");
        assert_eq!(completion.tool_calls[0].function.name, "delegate_to_brain");
        assert_eq!(
            completion.tool_calls[0].function.arguments,
            "{\"goal\":\"Включи техно\",\"mode\":\"new\"}"
        );

        let sent = captured.lock().await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["model"], "qwen3.8-omni-flash");
        assert_eq!(sent[0]["stream"], true);
        assert_eq!(sent[0]["reasoning_effort"], "none");
        assert_eq!(sent[0]["enable_thinking"], false);
        assert!(sent[0].get("thinking_budget").is_none());
        assert_eq!(sent[0]["tools"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn build_front_messages_caps_history_and_formats_brain_narration() {
        let ctx = FrontPromptContext {
            profile_excerpt: Some("Имя владельца: Валера.".to_string()),
            active_work_block: Some("[ACTIVE_TASKS]\n- w1 | NYT | status=running\n[/ACTIVE_TASKS]".to_string()),
            media_hint: Some(format_front_media_hint(MediaPlaybackSettings::default())),
            recent_history: (0..20)
                .map(|i| FrontHistoryMessage {
                    role: if i % 2 == 0 { "user" } else { "assistant" }.to_string(),
                    content: format!("Сообщение номер {i}"),
                    tool_annotation: None,
                })
                .collect(),
            user_text: None,
            brain_event: Some(BrainNarrationEvent::Result {
                task_id: "w1".to_string(),
                title: "Новости NYT".to_string(),
                status: "completed".to_string(),
                summary: "Главные новости дня: открыта новая миссия.".to_string(),
            }),
        };

        let msgs = build_front_messages(&ctx);
        assert_eq!(msgs[0].role, "system");
        let sys = msgs[0].content.as_deref().unwrap();
        assert!(sys.contains("Имя владельца: Валера."));
        assert!(sys.contains("[ACTIVE_WORK]"));
        assert!(!sys.contains("[ACTIVE_TASKS]"));
        // 1 system + <= 12 history + 1 brain narration
        assert!(msgs.len() <= 14);
        let last = msgs.last().unwrap();
        assert_eq!(last.role, "user");
        assert!(last.content.as_deref().unwrap().contains("[BRAIN_RESULT task_id=w1"));
    }

    #[tokio::test]
    async fn single_pass_memory_recall_runs_two_calls_and_narration_is_tool_free() {
        let mock = MockVoiceFrontBackend::new(vec![
            MockFrontResponse::text_and_tools(
                Vec::<String>::new(),
                vec![FrontToolCall {
                    id: "call_mem_1".to_string(),
                    kind: "function".to_string(),
                    function: FrontToolFunction {
                        name: "memory_recall".to_string(),
                        arguments: "{\"query\":\"любимая группа\"}".to_string(),
                    },
                }],
            ),
            MockFrontResponse::text_chunks(["[[D:CONT]] Твоя любимая группа — HIM."]),
            MockFrontResponse::text_chunks(["[[D:CONT]] В NYT сегодня три главные новости."]),
        ]);

        let mem_cfg = crate::config::MemoryConfig {
            qdrant_mock: true,
            ..Default::default()
        };
        let store = QdrantMemoryStore::new(mem_cfg, None);
        store.initialize().await;
        store
            .upsert_node(crate::qdrant_memory::UpsertMemoryInput {
                id: Some("fact:fav-band".to_string()),
                group: "fact".to_string(),
                title: "Любимая группа".to_string(),
                summary: "Любимая группа владельца — HIM.".to_string(),
                body: "HIM".to_string(),
                tags: vec!["music".to_string()],
                concepts: BTreeMap::from([("группа".to_string(), 1.0), ("him".to_string(), 1.0)]),
                edges: vec![],
                importance: 0.9,
                supersedes: vec![],
            })
            .await;

        let vf = VoiceFrontClient::new(
            Arc::clone(&mock) as Arc<dyn VoiceFrontBackend>,
            Arc::new(OpenCodeConfig::default),
        );
        vf.set_memory_store(store);

        let ctx = FrontPromptContext {
            user_text: Some("Какая у меня любимая группа?".to_string()),
            ..Default::default()
        };
        let outcome = vf
            .run_turn(
                &ctx,
                ResponseAudioTarget::Station,
                Arc::new(|_| Box::pin(async {})),
                None,
            )
            .await
            .unwrap();
        assert_eq!(outcome.llm_calls, 2);
        assert!(!outcome.delegated_async);
        assert!(outcome.text.contains("HIM"));

        let narr_ctx = FrontPromptContext {
            brain_event: Some(BrainNarrationEvent::Result {
                task_id: "w1".to_string(),
                title: "NYT".to_string(),
                status: "completed".to_string(),
                summary: "Три главные новости.".to_string(),
            }),
            ..Default::default()
        };
        let narr = vf
            .narrate_brain_event(&narr_ctx, Arc::new(|_| Box::pin(async {})))
            .await
            .unwrap();
        assert!(narr.text.contains("три главные новости"));
        let reqs = mock.requests.lock().await;
        assert_eq!(reqs.len(), 3);
        assert!(reqs[2].tools.is_empty(), "narrate_brain_event must be tool-free");
    }

    #[tokio::test]
    async fn http_voice_front_propagates_sse_and_json_errors_and_scopes_enable_thinking_to_qwen() {
        let mode = Arc::new(Mutex::new(0u8));
        let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
        let state = (Arc::clone(&mode), Arc::clone(&captured));

        let app = Router::new()
            .route(
                "/chat/completions",
                post(
                    move |State((mode_s, cap)): State<(Arc<Mutex<u8>>, Arc<Mutex<Vec<Value>>>)>,
                          Json(body): Json<Value>| async move {
                        cap.lock().await.push(body);
                        let cur = *mode_s.lock().await;
                        match cur {
                            0 => (
                                [(CONTENT_TYPE, "text/event-stream")],
                                "data: {\"error\":{\"message\":\"Rate limit exceeded\",\"type\":\"rate_limit_error\"}}\n\n"
                                    .to_string(),
                            ),
                            1 => (
                                [(CONTENT_TYPE, "text/event-stream")],
                                "event: error\ndata: {\"message\":\"Upstream overloaded\"}\n\n"
                                    .to_string(),
                            ),
                            2 => (
                                [(CONTENT_TYPE, "application/json")],
                                "{\"error\":{\"message\":\"Bad gateway payload\"}}".to_string(),
                            ),
                            _ => (
                                [(CONTENT_TYPE, "text/event-stream")],
                                "data: {\"choices\":[{\"delta\":{\"content\":\"[[D:END]] Ok.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                                    .to_string(),
                            ),
                        }
                    },
                ),
            )
            .with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = OpenCodeConfig {
            base_url: format!("http://{addr}"),
            ..OpenCodeConfig::default()
        };
        let backend = HttpVoiceFrontClient::from_config(cfg);
        let noop_cb: FrontDeltaCallback = Arc::new(|_| Box::pin(async {}));

        // 1. HTTP 200 SSE frame with `data: {"error": ...}` must propagate Err
        *mode.lock().await = 0;
        let err1 = backend
            .stream_completion(
                FrontRequest {
                    model: "qwen3.8-omni-flash".to_string(),
                    effort: "none".to_string(),
                    messages: vec![FrontMessage::user("Привет")],
                    tools: Vec::new(),
                    tool_choice: None,
                },
                Arc::clone(&noop_cb),
            )
            .await
            .unwrap_err();
        assert!(err1.to_string().contains("Rate limit exceeded"), "got {err1}");

        // 2. HTTP 200 SSE frame with `event: error` must propagate Err
        *mode.lock().await = 1;
        let err2 = backend
            .stream_completion(
                FrontRequest {
                    model: "qwen3.8-omni-flash".to_string(),
                    effort: "none".to_string(),
                    messages: vec![FrontMessage::user("Привет")],
                    tools: Vec::new(),
                    tool_choice: None,
                },
                Arc::clone(&noop_cb),
            )
            .await
            .unwrap_err();
        assert!(err2.to_string().contains("Upstream overloaded"), "got {err2}");

        // 3. HTTP 200 application/json with `{"error": ...}` must propagate Err
        *mode.lock().await = 2;
        let err3 = backend
            .stream_completion(
                FrontRequest {
                    model: "qwen3.8-omni-flash".to_string(),
                    effort: "none".to_string(),
                    messages: vec![FrontMessage::user("Привет")],
                    tools: Vec::new(),
                    tool_choice: None,
                },
                Arc::clone(&noop_cb),
            )
            .await
            .unwrap_err();
        assert!(err3.to_string().contains("Bad gateway payload"), "got {err3}");

        // 4. Non-Qwen model omits DashScope-specific `enable_thinking` while keeping `reasoning_effort`
        *mode.lock().await = 3;
        let ok = backend
            .stream_completion(
                FrontRequest {
                    model: "gpt-4o-mini".to_string(),
                    effort: "low".to_string(),
                    messages: vec![FrontMessage::user("Hi")],
                    tools: Vec::new(),
                    tool_choice: None,
                },
                Arc::clone(&noop_cb),
            )
            .await
            .unwrap();
        assert_eq!(ok.text, "[[D:END]] Ok.");

        server.abort();

        let sent = captured.lock().await;
        assert_eq!(sent[0]["enable_thinking"], false);
        assert_eq!(sent[3]["model"], "gpt-4o-mini");
        assert_eq!(sent[3]["reasoning_effort"], "low");
        assert!(
            sent[3].get("enable_thinking").is_none(),
            "non-Qwen model must not send DashScope enable_thinking"
        );
    }

    #[tokio::test]
    async fn http_voice_front_retries_once_on_initial_429_and_does_not_retry_400() {
        use axum::http::StatusCode;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let attempts = Arc::new(AtomicUsize::new(0));
        let mode_400 = Arc::new(AtomicUsize::new(0));
        let state = (Arc::clone(&attempts), Arc::clone(&mode_400));

        let app = Router::new()
            .route(
                "/chat/completions",
                post(
                    move |State((att, m400)): State<(Arc<AtomicUsize>, Arc<AtomicUsize>)>| async move {
                        let n = att.fetch_add(1, Ordering::SeqCst);
                        if m400.load(Ordering::SeqCst) == 1 {
                            return (
                                StatusCode::BAD_REQUEST,
                                [(CONTENT_TYPE, "application/json")],
                                "{\"error\":\"bad request\"}".to_string(),
                            );
                        }
                        if n == 0 {
                            (
                                StatusCode::TOO_MANY_REQUESTS,
                                [(CONTENT_TYPE, "text/plain")],
                                "The inference service is overloaded.".to_string(),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                [(CONTENT_TYPE, "text/event-stream")],
                                "data: {\"choices\":[{\"delta\":{\"content\":\"[[D:END]] Готово.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                                    .to_string(),
                            )
                        }
                    },
                ),
            )
            .with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = OpenCodeConfig {
            base_url: format!("http://{addr}"),
            ..OpenCodeConfig::default()
        };
        let backend = HttpVoiceFrontClient::from_config(cfg);
        let deltas = Arc::new(Mutex::new(Vec::<String>::new()));
        let d_ref = Arc::clone(&deltas);
        let on_delta: FrontDeltaCallback = Arc::new(move |chunk| {
            let d = Arc::clone(&d_ref);
            Box::pin(async move {
                d.lock().await.push(chunk);
            })
        });

        let res = backend
            .stream_completion(
                FrontRequest {
                    model: "qwen3.8-omni-flash".to_string(),
                    effort: "none".to_string(),
                    messages: vec![FrontMessage::user("Привет")],
                    tools: Vec::new(),
                    tool_choice: None,
                },
                Arc::clone(&on_delta),
            )
            .await
            .expect("transient 429 must succeed on single retry");
        assert_eq!(res.text, "[[D:END]] Готово.");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(deltas.lock().await.as_slice(), &["[[D:END]] Готово."]);

        // Non-transient 400 must fail immediately without retrying
        attempts.store(0, Ordering::SeqCst);
        mode_400.store(1, Ordering::SeqCst);
        let err = backend
            .stream_completion(
                FrontRequest {
                    model: "qwen3.8-omni-flash".to_string(),
                    effort: "none".to_string(),
                    messages: vec![FrontMessage::user("Привет")],
                    tools: Vec::new(),
                    tool_choice: None,
                },
                on_delta,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("VoiceFront HTTP 400"), "got {err}");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        server.abort();
    }

    #[tokio::test]
    async fn delegate_to_brain_sets_assistant_work_kind_while_task_spawn_stays_background() {
        let state = crate::state::StateStore::new(false);
        let opencode = OpenCodeClient::new(
            crate::config::OpenCodeConfig {
                mock_mode: true,
                ..Default::default()
            },
            Some(state.clone()),
            None,
        );
        opencode.start().await.unwrap();
        let mgr = BackgroundTaskManager::new(Arc::clone(&opencode), state.clone(), None).await;

        let mock = MockVoiceFrontBackend::new(vec![MockFrontResponse::text_and_tools(
            ["[[D:END]] Сейчас открою кота."],
            vec![FrontToolCall {
                id: "call_cat_1".to_string(),
                kind: "function".to_string(),
                function: FrontToolFunction {
                    name: "delegate_to_brain".to_string(),
                    arguments: "{\"goal\":\"Открой cataas.com/cat в браузере\",\"mode\":\"new\"}"
                        .to_string(),
                },
            }],
        )]);
        let vf = VoiceFrontClient::new(
            Arc::clone(&mock) as Arc<dyn VoiceFrontBackend>,
            Arc::new(OpenCodeConfig::default),
        );
        vf.set_task_manager(Arc::clone(&mgr));

        let outcome = vf
            .run_turn(
                &FrontPromptContext {
                    user_text: Some("Открой кота в браузере".to_string()),
                    ..Default::default()
                },
                ResponseAudioTarget::Station,
                Arc::new(|_| Box::pin(async {})),
                None,
            )
            .await
            .unwrap();
        assert!(outcome.delegated_async);
        let aw_id = outcome
            .delegated_task_ids
            .first()
            .expect("delegated task_id");
        let aw_rec = state.get_task(aw_id).expect("assistant_work task in state");
        assert_eq!(aw_rec.kind, TASK_KIND_ASSISTANT_WORK);

        // Explicit task_spawn keeps default "background" kind
        let bg_res = mgr
            .spawn("Долгий аудит", "Проверь все логи", None)
            .await;
        assert_eq!(bg_res["ok"], true);
        let bg_id = bg_res["task_id"].as_str().unwrap();
        let bg_rec = state.get_task(bg_id).expect("background task in state");
        assert_eq!(bg_rec.kind, crate::state::TASK_KIND_BACKGROUND);

        mgr.stop_all().await;
        opencode.stop().await;
    }

    #[tokio::test]
    async fn phantom_promise_guard_triggers_single_forced_tool_retry_without_duplicate_speech() {
        assert!(looks_like_action_promise(
            "[[D:END]] Сейчас проверю погоду в Москве.",
            false
        ));
        assert!(looks_like_action_promise("Ищу свежие новости.", false));
        assert!(!looks_like_action_promise(
            "Люди часто ищут смысл жизни.",
            false
        ));
        assert!(!looks_like_action_promise(
            "[[D:END]] Доброе утро! Чем помочь?",
            false
        ));

        let state = crate::state::StateStore::new(false);
        let opencode = OpenCodeClient::new(
            crate::config::OpenCodeConfig {
                mock_mode: true,
                ..Default::default()
            },
            Some(state.clone()),
            None,
        );
        opencode.start().await.unwrap();
        let mgr = BackgroundTaskManager::new(Arc::clone(&opencode), state.clone(), None).await;

        let mock = MockVoiceFrontBackend::new(vec![
            // Round 0 promises action without calling any tool.
            MockFrontResponse::text_chunks(["[[D:END]] Сейчас проверю погоду."]),
            // Forced tool retry calls delegate_to_brain (any text emitted must stay muted).
            MockFrontResponse::text_and_tools(
                ["Дубль текста не должен прозвучать"],
                vec![FrontToolCall {
                    id: "call_guard_1".to_string(),
                    kind: "function".to_string(),
                    function: FrontToolFunction {
                        name: "delegate_to_brain".to_string(),
                        arguments: "{\"goal\":\"Проверь погоду в Москве\",\"mode\":\"new\"}"
                            .to_string(),
                    },
                }],
            ),
        ]);
        let vf = VoiceFrontClient::new(
            Arc::clone(&mock) as Arc<dyn VoiceFrontBackend>,
            Arc::new(OpenCodeConfig::default),
        );
        vf.set_task_manager(Arc::clone(&mgr));

        let spoken = Arc::new(tokio::sync::Mutex::new(String::new()));
        let spoken_ref = Arc::clone(&spoken);
        let outcome = vf
            .run_turn(
                &FrontPromptContext {
                    user_text: Some("Какая сейчас погода в Москве?".to_string()),
                    ..Default::default()
                },
                ResponseAudioTarget::Station,
                Arc::new(move |delta| {
                    let s = Arc::clone(&spoken_ref);
                    Box::pin(async move {
                        s.lock().await.push_str(&delta);
                    })
                }),
                None,
            )
            .await
            .unwrap();

        assert!(outcome.phantom_guard_retried);
        assert!(outcome.delegated_async);
        assert_eq!(outcome.llm_calls, 2);
        let spoken_text = spoken.lock().await.clone();
        assert_eq!(spoken_text, "[[D:END]] Сейчас проверю погоду.");
        let reqs = mock.requests.lock().await;
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].tool_choice, None);
        assert_eq!(reqs[1].tool_choice.as_deref(), Some("required"));
        drop(reqs);

        mgr.stop_all().await;
        opencode.stop().await;
    }

    #[tokio::test]
    async fn phantom_promise_guard_skips_active_work_status_and_negated_refusals() {
        // Unit checks for negated refusals and progressive [ACTIVE_WORK] status updates.
        assert!(!looks_like_action_promise(
            "[[D:END]] Сейчас не найду это, нет доступа.",
            false
        ));
        assert!(!looks_like_action_promise(
            "[[D:END]] Не открою этот сайт.",
            false
        ));
        assert!(!looks_like_action_promise(
            "[[D:END]] Я не могу проверить почту сейчас.",
            false
        ));
        assert!(!looks_like_action_promise(
            "[[D:END]] Не смогу запустить это прямо сейчас.",
            false
        ));
        assert!(!looks_like_action_promise(
            "[[D:END]] Я не буду открывать этот файл.",
            false
        ));
        assert!(!looks_like_action_promise(
            "[[D:END]] Я ещё ищу погоду, подожди секунду.",
            true
        ));
        assert!(!looks_like_action_promise(
            "[[D:END]] Я ещё проверяю почту, подожди минуту.",
            true
        ));
        assert!(!looks_like_action_promise(
            "[[D:END]] Пока подбираю плейлист, подожди.",
            true
        ));
        // Without active work, progressive search promise still triggers the guard.
        assert!(looks_like_action_promise(
            "[[D:END]] Я ещё ищу погоду, подожди секунду.",
            false
        ));

        // End-to-end VoiceFrontClient turns must NOT force a second tool_choice="required" call.
        let mock = MockVoiceFrontBackend::new(vec![
            MockFrontResponse::text_chunks(["[[D:END]] Я ещё ищу погоду, подожди секунду."]),
            MockFrontResponse::text_chunks(["[[D:END]] Сейчас не найду это, нет доступа."]),
            MockFrontResponse::text_chunks(["[[D:END]] Не открою этот сайт."]),
        ]);
        let vf = VoiceFrontClient::new(
            Arc::clone(&mock) as Arc<dyn VoiceFrontBackend>,
            Arc::new(OpenCodeConfig::default),
        );

        let active_ctx = FrontPromptContext {
            user_text: Some("Ну как там с погодой?".to_string()),
            active_work_block: Some("[ACTIVE_WORK]\n- task_1: Погода (running)".to_string()),
            ..Default::default()
        };
        let out1 = vf
            .run_turn(
                &active_ctx,
                ResponseAudioTarget::Station,
                Arc::new(|_| Box::pin(async {})),
                None,
            )
            .await
            .unwrap();
        assert!(!out1.phantom_guard_retried);
        assert_eq!(out1.llm_calls, 1);

        let refusal_ctx = FrontPromptContext {
            user_text: Some("Найди секретный файл".to_string()),
            ..Default::default()
        };
        let out2 = vf
            .run_turn(
                &refusal_ctx,
                ResponseAudioTarget::Station,
                Arc::new(|_| Box::pin(async {})),
                None,
            )
            .await
            .unwrap();
        assert!(!out2.phantom_guard_retried);
        assert_eq!(out2.llm_calls, 1);

        let out3 = vf
            .run_turn(
                &refusal_ctx,
                ResponseAudioTarget::Station,
                Arc::new(|_| Box::pin(async {})),
                None,
            )
            .await
            .unwrap();
        assert!(!out3.phantom_guard_retried);
        assert_eq!(out3.llm_calls, 1);

        let reqs = mock.requests.lock().await;
        assert_eq!(reqs.len(), 3);
        assert!(reqs.iter().all(|r| r.tool_choice.is_none()));
    }

    #[test]
    fn build_front_messages_preserves_tool_annotation_under_truncation() {
        let long_body = "Очень длинный ответ ассистента с множеством подробностей. ".repeat(15);
        assert!(
            long_body.len() > HISTORY_MSG_MAX_BYTES,
            "test fixture must exceed HISTORY_MSG_MAX_BYTES"
        );
        let ann = "[tool: media_play_browser_audio, agent-browser]";
        let ctx = FrontPromptContext {
            recent_history: vec![
                FrontHistoryMessage {
                    role: "assistant".to_string(),
                    content: long_body.clone(),
                    tool_annotation: Some(ann.to_string()),
                },
                FrontHistoryMessage {
                    role: "assistant".to_string(),
                    content: long_body,
                    tool_annotation: Some("[no_tool_called]".to_string()),
                },
            ],
            user_text: Some("Что ты только что включил?".to_string()),
            ..Default::default()
        };

        let msgs = build_front_messages(&ctx);
        let assistants: Vec<&str> = msgs
            .iter()
            .filter(|m| m.role == "assistant")
            .filter_map(|m| m.content.as_deref())
            .collect();
        assert_eq!(assistants.len(), 2);
        assert!(
            assistants[0].ends_with(&format!(" {ann}")),
            "tool provenance must survive 450-byte truncation: {}",
            assistants[0]
        );
        assert!(assistants[0].len() <= HISTORY_MSG_MAX_BYTES);
        assert!(
            assistants[1].ends_with(" [no_tool_called]"),
            "[no_tool_called] must survive 450-byte truncation: {}",
            assistants[1]
        );
        assert!(assistants[1].len() <= HISTORY_MSG_MAX_BYTES);
    }
}
