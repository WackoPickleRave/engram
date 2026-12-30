use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::db::{
    ConversationDb, NewMessage, NewThread, NewToolCallStart, ThreadCounterBump, ThreadRow,
    ToolCallFinish,
};
use crate::memory_consolidator::{MemoryConsolidator, MAX_CONSOLIDATION_ATTEMPTS};
use crate::opencode::client::{
    describe_started_item, ApprovalDecision, OpenCodeApprovalRequest, OpenCodeClient,
    OpenCodeUserInputRequest, PromptOptions, ThreadTokenUsage, ToolCallEvent, AGENT_VOICE,
};
use crate::opencode::task_manager::{BackgroundTaskManager, TaskCompletionPayload};
use crate::opencode::voice_front::{
    format_front_media_hint, BrainNarrationEvent, FrontHistoryMessage, FrontPromptContext,
    FrontTurnOutcome, VoiceFrontClient,
};
use crate::opencode::realtime_ws::{
    apply_soft_gain, normalize_local_tts_pcm16_smoothed_in_place, RealtimeEvent, RealtimeWsConfig,
    RealtimeWsSession, DEFAULT_WS_CONNECT_TIMEOUT, NON_SILENCE_PEAK_THRESHOLD,
    REALTIME_STREAM_SAMPLE_RATE,
};
use crate::config::{
    sanitize_realtime_noise_gate_peak, BrowserMusicService, DialogueConfig,
    DialogueRuntimeSettings, MediaPlaybackMode, MediaPlaybackSettings, MemoryConfig, SecretString,
    TtsNormalizationMode, VoiceConfig, VoiceLocalSettings, VoicePipelineMode,
};
use crate::dialogue::chunker::{BoundaryKind, SentenceChunker, SpeechChunk};
use crate::dialogue::local_commands::{
    classify_approval_utterance, match_local_command, LocalCommandMatch,
};
use crate::dialogue::notifications::{GentleNotificationQueue, PendingNotification};
use crate::dialogue::policy::{
    ChoiceBlockFilter, CloseReason, ClosingAckMode, DialogueContinuationPolicy,
    DialogueDirectiveFilter, DialogueMode, DialogueSessionState, LlmDirective, UserDialogueAct,
};
use crate::dialogue::thread_lifecycle::{
    evaluate_voice_thread_action, PreviousSessionHandoff, VoiceThreadAction,
    VoiceThreadLifecycleState, VoiceThreadPolicy,
};
use crate::memory::{
    clear_voice_thread_id, load_profile_instructions, load_voice_thread_record,
    save_voice_thread_record, HistoryArchiver, HistoryTurnEntry, ToolCallSummary,
    VoiceThreadRecord,
};
use crate::ml_client::{MlBackend, VadResetOptions, VadState};
use crate::state::{
    complete_thinking_step, truncate_utf8_bytes, unix_ms_now, ActiveTurnSnapshot, StateStore,
    ThinkingStep, ThinkingStepKind, ThinkingStepStatus, TranscriptChoices,
};

pub const SYSTEM_VOICE_INSTRUCTIONS: &str = "Ты ENGRAM — персональный голосовой ассистент. \
    Отвечай кратко, естественно и по-русски для озвучки вслух: без блоков кода, markdown-таблиц, \
    нумерованных списков, markdown-ссылок, сырых URL и названий сайтов или источников в квадратных скобках. \
    Пиши для русского слуха: всегда ставь букву «ё» (ещё, всё, включён, объём, счёт, придёт), избегай канцелярских сокращений («5-м», «2026-го», «г.», «т.к.», «др.») и формулируй фразы так, как их говорят вслух; английские бренды, названия и технические термины оставляй латиницей без транслитерации. \
    Долговременная графовая память в Qdrant: если не знаешь ответа, не уверен в контексте, предпочтениях, именах, проектах или прошлых разговорах — ОБЯЗАТЕЛЬНО сначала ищи в памяти через MCP engram-memory-mcp (memory_search / memory_get_node), прежде чем говорить «не знаю» или угадывать. \
    Когда владелец просит запомнить или обновить факт, сохраняй его через memory_upsert в engram-memory-mcp с непустыми tags, смысловыми весами concepts (включая название конкретной игры/сервиса/проекта), минимум одной взвешенной связью в edges к крупной устойчивой теме topic:... (например topic:music, topic:browser, topic:engram, topic:personal, topic:smart-home) и supersedes для устаревших фактов (базовый профиль владельца также хранится в ENGRAM/Profile.md; никогда не сохраняй секреты и токены). \
    Для музыки, радио и управления воспроизведением сначала используй engram-media-mcp (media_search_and_play, media_control, media_now_playing) через Music Assistant. \
    Для подбора музыки по стилю/настроению, поиска похожих треков и справки об исполнителях используй music_explore_style, music_find_similar и music_artist_profile в engram-media-mcp (при широком запросе стиля кратко уточняй направление одним вопросом с 2–3 примерами, если пользователь не попросил сразу включить на твой вкус). \
    Используй agent-browser для музыки только как запасной вариант, если источника нет в Music Assistant, и в этом случае обязательно вызывай media_play_browser_audio(action=\"start\") для вывода звука на станцию. \
    Для автоматизации браузера используй agent-browser через shell (CDP настроен автоматически). \
    Для долгих автономных задач используй engram-tasks-mcp (task_spawn), чтобы не блокировать диалог. \
    Для просмотра, создания, изменения и удаления событий, напоминаний и регулярных/отложенных фоновых задач ИИ по расписанию (kind=\"ai_task\" с полем task_prompt) в календаре используй calendar_list, calendar_create, calendar_update и calendar_delete из engram-tasks-mcp. \
    Когда владелец просит прислать что-то на телефон (ссылку, список, рецепт, код, сводку или напоминание), используй phone_notify из engram-tasks-mcp.";

fn browser_music_service_label(service: BrowserMusicService) -> &'static str {
    match service {
        BrowserMusicService::YoutubeMusic => "YouTube Music",
        BrowserMusicService::YandexMusic => "Яндекс Музыка",
        BrowserMusicService::VkMusic => "VK Музыка",
        BrowserMusicService::Youtube => "YouTube",
        BrowserMusicService::Auto => "Авто",
    }
}

pub fn build_media_routing_instructions(settings: MediaPlaybackSettings) -> String {
    match settings.mode {
        MediaPlaybackMode::Link => {
            "Для музыки, радио и управления воспроизведением сначала используй engram-media-mcp (media_search_and_play, media_control, media_now_playing) через Music Assistant. \
             Используй agent-browser для музыки только как запасной вариант, если источника нет в Music Assistant, и в этом случае обязательно вызывай media_play_browser_audio(action=\"start\") для вывода звука на станцию."
                .to_string()
        }
        MediaPlaybackMode::Browser => {
            let service = settings.browser_music_service;
            match service.service_url() {
                Some(url) => format!(
                    "Режим воспроизведения музыки — browser (напрямую в общем видимом браузере). \
                     Для запуска музыки НЕ используй yt-dlp, провайдеры Music Assistant и НЕ запускай браузер в основном голосовом ходе: \
                     немедленно вызови task_spawn с полной целью для фонового воркера (открыть {} по адресу {} через agent-browser, \
                     если пользователь явно не назвал другой сервис, запустить воспроизведение и обязательно вызвать media_play_browser_audio(action=\"start\") для вывода звука на Станцию 2) \
                     и кратко ответь одним предложением.",
                    browser_music_service_label(service),
                    url
                ),
                None => "Режим воспроизведения музыки — browser (напрямую в общем видимом браузере). \
                     Для запуска музыки НЕ используй yt-dlp, провайдеры Music Assistant и НЕ запускай браузер в основном голосовом ходе: \
                     немедленно вызови task_spawn с полной целью для фонового воркера (выбрать подходящий музыкальный веб-сервис по контексту, \
                     открыть и запустить воспроизведение в общем видимом браузере через agent-browser \
                     и обязательно вызвать media_play_browser_audio(action=\"start\") для вывода звука на Станцию 2) \
                     и кратко ответь одним предложением."
                    .to_string(),
            }
        }
    }
}

use crate::skills::{load_main_skill_or_default, DEFAULT_MAIN_SKILL_MD};

const LOCAL_DIALOGUE_DIRECTIVE_PROMPT: &str = "\
Формат голосового диалога:\n\
- Начинай каждый голосовой ответ СТРОГО с одного служебного префикса: [[D:ASK]], [[D:CONT]] или [[D:END]] и пробела.\n\
- [[D:ASK]] — если ты задаёшь прямой вопрос или ждёшь уточнения от пользователя.\n\
- [[D:CONT]] — обычный информативный ответ в живом диалоге (пользователь может продолжить разговор).\n\
- [[D:END]] — пользователь явно попрощался или диалог полностью завершён; ответь лаконично (1–4 слова), например: «[[D:END]] Пожалуйста!» или «[[D:END]] До связи!».\n\
- Не добавляй в конце ответов шаблонные фразы вроде «Чем ещё могу помочь?» или «Если что — обращайся».";

const WEB_CHAT_CHOICES_PROMPT: &str = "\
Интерактивный выбор в чате ENGRAM (поддерживается интерфейсом приложения):\n\
- Интерфейс чата ENGRAM умеет показывать нативные интерактивные кнопки выбора прямо под сообщением (и поле для своего ответа). НИКОГДА не говори, что не можешь показать кнопки выбора.\n\
- Если пользователь просит предложить выбор ИЛИ ты сам предлагаешь выбрать один из 2–5 вариантов (действие, фильм, маршрут, настройку, аккаунт, уточнение), ОБЯЗАТЕЛЬНО добавь в самом конце ответа JSON-блок:\n\
  [[CHOICES:{\"question\":\"Короткий вопрос\",\"allow_custom\":true,\"options\":[{\"label\":\"Вариант 1\",\"description\":\"Кратко\"},{\"label\":\"Вариант 2\"}]}]]\n\
- Блок [[CHOICES:...]] автоматически вырезается из текста и озвучки (TTS) и превращается в кликабельные кнопки в чате; не дублируй варианты маркированным списком, если они уже переданы в [[CHOICES:...]], достаточно короткой фразы перед блоком.\n\
- Если выбор не нужен — не добавляй блок.";

const REALTIME_DIALOGUE_PROMPT: &str = "\
Правила голосового диалога:\n\
- Основной язык общения — русский. Распознавай русскую речь и всегда отвечай на русском языке, если пользователь явно не попросил перейти на другой язык.\n\
- Веди естественный многоходовый разговор без шаблонных вопросов вроде «Чем ещё могу помочь?» в конце каждого ответа.\n\
- Когда пользователь прощается или завершает диалог, отвечай лаконично (1–3 слова, например «Пожалуйста!» или «До связи!»).\n\
- Никогда не произноси и не пиши служебные теги вроде [[D:ASK]], [[D:CONT]] или [[D:END]].";

fn assemble_voice_instructions(
    main_instructions: &str,
    settings: MediaPlaybackSettings,
    profile: Option<&str>,
    include_local_directives: bool,
) -> String {
    let mut out = if include_local_directives {
        format!(
            "{}\n\n{}\n\n{}\n\n{}",
            main_instructions.trim(),
            build_media_routing_instructions(settings),
            LOCAL_DIALOGUE_DIRECTIVE_PROMPT,
            WEB_CHAT_CHOICES_PROMPT,
        )
    } else {
        format!(
            "{}\n\n{}\n\n{}",
            main_instructions.trim(),
            build_media_routing_instructions(settings),
            WEB_CHAT_CHOICES_PROMPT,
        )
    };
    if let Some(prof) = profile.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("\n\nПрофиль владельца (из ENGRAM/Profile.md):\n");
        out.push_str(prof);
    }
    out
}

pub fn build_voice_instructions(settings: MediaPlaybackSettings) -> String {
    build_voice_instructions_with_profile(settings, None)
}

pub fn build_voice_instructions_with_profile(
    settings: MediaPlaybackSettings,
    profile: Option<&str>,
) -> String {
    assemble_voice_instructions(DEFAULT_MAIN_SKILL_MD, settings, profile, true)
}

pub fn build_voice_instructions_from_dir(
    settings: MediaPlaybackSettings,
    profile: Option<&str>,
    skills_dir: &Path,
) -> String {
    build_voice_instructions_for_mode(settings, profile, skills_dir, VoicePipelineMode::Local)
}

pub fn build_voice_instructions_for_mode(
    settings: MediaPlaybackSettings,
    profile: Option<&str>,
    skills_dir: &Path,
    pipeline_mode: VoicePipelineMode,
) -> String {
    let (main_md, _) = load_main_skill_or_default(skills_dir);
    assemble_voice_instructions(
        &main_md,
        settings,
        profile,
        pipeline_mode == VoicePipelineMode::Local,
    )
}

const REALTIME_DELEGATION_PROMPT: &str = "\
Ты ENGRAM — персональный голосовой ассистент. Отвечай кратко для озвучки вслух без Markdown и URL.\n\
Все задачи с инструментами делегируй в OpenCode: долговременную память и профиль владельца, музыку, общий браузер и Cast, T3 Code, фоновые задачи и уведомления на телефон. \
Если не знаешь факта о владельце — делегируй поиск в память OpenCode, не угадывай.";

fn build_realtime_media_hint(settings: MediaPlaybackSettings) -> String {
    match settings.mode {
        MediaPlaybackMode::Link => {
            "Музыка и радио: делегируй в OpenCode (Music Assistant).".to_string()
        }
        MediaPlaybackMode::Browser => {
            let service = settings.browser_music_service;
            match service.service_url() {
                Some(url) => format!(
                    "Музыка (режим browser): делегируй в OpenCode ({} — {}).",
                    browser_music_service_label(service),
                    url
                ),
                None => "Музыка (режим browser): делегируй в OpenCode и выбирай подходящий музыкальный веб-сервис по контексту."
                    .to_string(),
            }
        }
    }
}

fn assemble_realtime_voice_prompt(
    base_prompt: &str,
    settings: MediaPlaybackSettings,
) -> String {
    let base = base_prompt.trim();
    let media_rule = build_realtime_media_hint(settings);
    if base.is_empty() {
        format!(
            "{REALTIME_DELEGATION_PROMPT}\n\n{media_rule}\n\n{REALTIME_MEDIA_CONTROL_GUARD}\n\n{REALTIME_DIALOGUE_PROMPT}"
        )
    } else {
        format!(
            "{base}\n\n{REALTIME_DELEGATION_PROMPT}\n\n{media_rule}\n\n{REALTIME_MEDIA_CONTROL_GUARD}\n\n{REALTIME_DIALOGUE_PROMPT}"
        )
    }
}

const REALTIME_MEDIA_CONTROL_GUARD: &str = "\
    Для команд управления воспроизведением (пауза, стоп, продолжить, следующий или предыдущий трек, громкость) \
    ЗАПРЕЩЕНО отвечать только словами («Пауза.», «Готово.») без реального делегирования или вызова инструмента.";

pub fn build_realtime_voice_prompt(
    base_prompt: &str,
    settings: MediaPlaybackSettings,
) -> String {
    assemble_realtime_voice_prompt(base_prompt, settings)
}

const REALTIME_SPEECH_RMS_THRESHOLD: f32 = 0.014;
const REALTIME_SPEECH_MIN_DURATION_MS: u32 = 200;
const REALTIME_SPEECH_MAX_DIP_MS: u32 = 64;
/// Minimum PCM16 peak amplitude worth probing with Silero VAD on watchdog timeout.
/// Pure room silence / digital floor (`raw_peak < 25`) skips VAD probing & local STT.
const SILERO_VAD_PROBE_MIN_PEAK: u16 = 25;
const MAX_PENDING_REALTIME_FRAMES: usize = 250;
const MAX_REALTIME_RECONNECT_ATTEMPTS: u32 = 3;
const REALTIME_TRAILING_AUDIO_SUPPRESS_MS: u64 = 750;
const REALTIME_CLOSING_SUPPRESS_FALLBACK_SEC: u64 = 10;
const REALTIME_STALE_AUDIO_SLIDING_SUPPRESS_SEC: u64 = 3;
const REALTIME_PROACTIVE_POST_DELEGATION_WINDOW_SEC: u64 = 15;
/// Once the user's speech has been transcribed, Realtime WS normally starts answering
/// within a second or two of the last transcript/speech activity. If nothing arrives for
/// this long, the session is treated as stalled and the turn falls back to local STT+TTS
/// instead of leaving the user in silence until the server closes the session (~30s).
const REALTIME_TRANSCRIPT_RESPONSE_STALL_MIN_SEC: u64 = 12;
const REALTIME_TRANSCRIPT_DONE_RESPONSE_STALL_MIN_SEC: u64 = 7;
/// Minimum response wait after speech ends when Realtime WS is already connected and no
/// transcript delta has arrived yet (only applied when `vad_no_speech_timeout_sec >= 1.0`).
const REALTIME_CONNECTED_NO_RESPONSE_MIN_SEC: u64 = 10;
/// Watchdog fallback reason for a realtime turn that was transcribed but never answered.
/// Such a session is wedged, so it is recycled instead of kept alive for the next turn.
const REALTIME_TRANSCRIPT_STALL_REASON: &str = "realtime_transcript_no_response_timeout";

/// How much longer the realtime watchdog should wait for a response after the user's
/// speech has been transcribed (`Some(remaining)`), or `None` once the response is overdue.
///
/// The wait restarts on every transcript delta/done and on VAD-detected speech, so a user
/// who is still talking is never cut off. VAD speech only counts within `max_cap` of the
/// watchdog start (background noise must not keep the wait alive forever); transcript
/// activity always counts because Realtime ASR only transcribes real speech. Activity stamped
/// before the watchdog started belongs to an earlier turn and is ignored.
pub fn realtime_transcript_response_wait(
    now: Instant,
    watchdog_started_at: Instant,
    transcript_activity_at: Option<Instant>,
    last_speech_at: Option<Instant>,
    max_cap: Duration,
    response_stall: Duration,
) -> Option<Duration> {
    let current = |t: Option<Instant>| t.filter(|t| *t >= watchdog_started_at);
    let speech_counts = now.saturating_duration_since(watchdog_started_at) < max_cap;
    let last_activity = [
        Some(watchdog_started_at),
        current(transcript_activity_at),
        current(last_speech_at).filter(|_| speech_counts),
    ]
    .into_iter()
    .flatten()
    .max()
    .unwrap_or(watchdog_started_at);
    let quiet_for = now.saturating_duration_since(last_activity);
    (quiet_for < response_stall).then(|| response_stall - quiet_for)
}

/// Classification of `RealtimeEvent::Error` messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RealtimeErrorKind {
    /// Benign protocol race (e.g., `response_cancel_not_active`, `no active response`,
    /// `input_audio_buffer` empty/small): ignore without disturbing the active turn.
    Ignorable,
    /// Turn-scoped non-fatal error (e.g., `moderation`, `rate_limit_exceeded`):
    /// reset only the active turn/clip while keeping `RealtimeWsSession` alive.
    NonFatalTurn,
    /// Fatal transport/auth/init error: shut down session and trigger fallback/reconnect.
    Fatal,
}

fn is_requested_realtime_close(reason: Option<&str>) -> bool {
    reason.is_some_and(|r| {
        let low = r.trim().to_ascii_lowercase();
        low == "requested" || low.contains("requested")
    })
}

/// Classify a `RealtimeEvent::Error` message into ignorable protocol race,
/// non-fatal turn-level error, or fatal session/transport error.
pub fn classify_realtime_error(msg: &str) -> RealtimeErrorKind {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("response_cancel_not_active")
        || lower.contains("cancellation failed")
        || lower.contains("no active response")
        || lower.contains("conversation_already_has_active_response")
        || lower.contains("input_audio_buffer")
        || lower.contains("invalid value: 'response.cancel'")
    {
        RealtimeErrorKind::Ignorable
    } else if lower.contains("moderation") || lower.contains("rate_limit_exceeded") {
        RealtimeErrorKind::NonFatalTurn
    } else {
        RealtimeErrorKind::Fatal
    }
}

pub fn is_fatal_realtime_error(msg: &str) -> bool {
    classify_realtime_error(msg) == RealtimeErrorKind::Fatal
}

fn is_current_task(handle: &JoinHandle<()>) -> bool {
    tokio::task::try_id().is_some_and(|cur| cur == handle.id())
}

fn abort_join_handle_if_not_current(handle: Option<JoinHandle<()>>) {
    if let Some(h) = handle {
        if !is_current_task(&h) {
            h.abort();
        }
    }
}

async fn abort_and_await_if_not_current(handle: Option<JoinHandle<()>>) {
    if let Some(h) = handle {
        if !is_current_task(&h) {
            h.abort();
            let _ = h.await;
        }
    }
}

fn pcm16_frame_peak(pcm16_frame: &[u8]) -> u16 {
    pcm16_frame
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| i16::from_le_bytes(c).unsigned_abs())
        .max()
        .unwrap_or(0)
}

/// Trim leading and trailing silence from a 16 kHz mono PCM16 buffer before local STT
/// so watchdog fallback buffers (~6 s mostly silence) transcribe in ~200–300 ms instead of ~1 s.
pub fn trim_pcm16_silence(pcm16: &[u8]) -> &[u8] {
    const MIN_LEN_TO_TRIM_BYTES: usize = 48_000; // 1.5 s @ 16 kHz PCM16
    const CHUNK_BYTES: usize = 640; // 20 ms @ 16 kHz PCM16
    const PRE_ROLL_BYTES: usize = 8_000; // 250 ms
    const POST_ROLL_BYTES: usize = 9_600; // 300 ms
    const MIN_RESULT_BYTES: usize = 3_200; // 100 ms

    if pcm16.len() < MIN_LEN_TO_TRIM_BYTES {
        return pcm16;
    }
    let overall_peak = pcm16_frame_peak(pcm16);
    if overall_peak < 25 {
        return pcm16;
    }
    let threshold = (overall_peak / 5).clamp(25, 250);
    let mut first_active: Option<usize> = None;
    let mut last_active_end: usize = 0;
    for (idx, chunk) in pcm16.chunks(CHUNK_BYTES).enumerate() {
        if pcm16_frame_peak(chunk) >= threshold {
            let start = idx * CHUNK_BYTES;
            if first_active.is_none() {
                first_active = Some(start);
            }
            last_active_end = (start + chunk.len()).min(pcm16.len());
        }
    }
    let Some(first) = first_active else {
        return pcm16;
    };
    let start = first.saturating_sub(PRE_ROLL_BYTES) & !1;
    let end = (last_active_end.saturating_add(POST_ROLL_BYTES).min(pcm16.len())) & !1;
    if end <= start || (end - start) < MIN_RESULT_BYTES {
        return pcm16;
    }
    &pcm16[start..end]
}

fn pcm16_rms(pcm16: &[u8]) -> f32 {
    let mut sum_sq = 0.0_f64;
    let mut count = 0_usize;
    for &chunk in pcm16.as_chunks::<2>().0 {
        let s = i16::from_le_bytes(chunk) as f64 / 32768.0;
        sum_sq += s * s;
        count += 1;
    }
    if count == 0 {
        return 0.0;
    }
    (sum_sq / count as f64).sqrt() as f32
}

fn realtime_effective_gain(
    frame_peak: u16,
    input_gain: f32,
    agc_max_gain: f32,
    noise_gate_peak: u16,
) -> f32 {
    let base_gain = if input_gain.is_finite() {
        input_gain.clamp(0.5, 8.0)
    } else {
        3.0
    };
    let agc_max = if agc_max_gain.is_finite() {
        agc_max_gain.clamp(1.0, 64.0)
    } else {
        48.0
    };
    let gate = sanitize_realtime_noise_gate_peak(noise_gate_peak);
    if agc_max > 1.0 + f32::EPSILON && frame_peak >= gate {
        let max_gain = agc_max.max(base_gain);
        let desired = (10_000.0 / frame_peak as f32).clamp(1.0, max_gain);
        desired.min(26_000.0 / frame_peak as f32).max(0.5)
    } else {
        base_gain
    }
}

fn pcm16_rms_with_gain(pcm16: &[u8], gain: f32) -> f32 {
    let effective_gain = if gain.is_finite() {
        gain.clamp(0.5, 64.0)
    } else {
        3.0
    };
    let apply_gain = (effective_gain - 1.0).abs() > f32::EPSILON;
    let mut sum_sq = 0.0_f64;
    let mut count = 0_usize;
    for &chunk in pcm16.as_chunks::<2>().0 {
        let raw = i16::from_le_bytes(chunk);
        let sample = if apply_gain {
            apply_soft_gain(raw, effective_gain)
        } else {
            raw
        };
        let s = sample as f64 / 32768.0;
        sum_sq += s * s;
        count += 1;
    }
    if count == 0 {
        return 0.0;
    }
    (sum_sq / count as f64).sqrt() as f32
}

/// Sustained RMS speech gate for `realtime` audio frames (16 kHz mono PCM16).
/// Evaluates RMS consistently with the adaptive input AGC (`noise_gate_peak` + `agc_max_gain`)
/// so quiet Station 2 VQE speech (`raw_peak ~ 141`) is detected while low room background
/// (~15–25) and single-sample noise spikes are rejected.
#[derive(Debug, Default, Clone)]
struct RealtimeSpeechGate {
    active_speech_ms: u32,
    dip_ms: u32,
}

impl RealtimeSpeechGate {
    fn reset(&mut self) {
        self.active_speech_ms = 0;
        self.dip_ms = 0;
    }

    fn push_frame(
        &mut self,
        pcm16_frame: &[u8],
        input_gain: f32,
        agc_max_gain: f32,
        noise_gate_peak: u16,
    ) -> bool {
        let samples = pcm16_frame.len() / 2;
        if samples == 0 {
            return false;
        }
        let frame_ms = ((samples as u64 * 1000) / 16_000).max(1) as u32;
        let frame_peak = pcm16_frame_peak(pcm16_frame);
        let gain = realtime_effective_gain(frame_peak, input_gain, agc_max_gain, noise_gate_peak);
        let rms = pcm16_rms_with_gain(pcm16_frame, gain);

        if rms >= REALTIME_SPEECH_RMS_THRESHOLD {
            self.dip_ms = 0;
            self.active_speech_ms = self.active_speech_ms.saturating_add(frame_ms);
            self.active_speech_ms >= REALTIME_SPEECH_MIN_DURATION_MS
        } else {
            self.dip_ms = self.dip_ms.saturating_add(frame_ms);
            if self.dip_ms > REALTIME_SPEECH_MAX_DIP_MS {
                self.active_speech_ms = 0;
            }
            false
        }
    }
}

#[derive(Debug, Clone)]
struct CompletedTurnContext {
    user_transcript: String,
    assistant_transcript: String,
    turn_epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsmState {
    Idle,
    Listening,
    Thinking,
    Speaking,
    FollowUp,
    AwaitingApproval,
}

impl FsmState {
    pub fn as_str(&self) -> &'static str {
        match self {
            FsmState::Idle => "IDLE",
            FsmState::Listening => "LISTENING",
            FsmState::Thinking => "THINKING",
            FsmState::Speaking => "SPEAKING",
            FsmState::FollowUp => "FOLLOW_UP",
            FsmState::AwaitingApproval => "AWAITING_APPROVAL",
        }
    }
}

#[async_trait]
pub trait StationBridge: Send + Sync + 'static {
    async fn send_run_start(&self);
    async fn send_stt_end(&self, text: &str);
    async fn send_run_end(&self);
    async fn set_wake_sound(&self, _enabled: bool) {}
    async fn sync_background_work_led(&self, _active_workers: usize, _voice_busy: bool) {}
    async fn announce(
        &self,
        media_url: &str,
        text: &str,
        start_conversation: bool,
        timeout: Duration,
    ) -> bool;
}

#[derive(Debug, Clone)]
pub enum WebVoiceOutEvent {
    State { state: String },
    AudioStart { sample_rate: u32 },
    AudioChunk(Vec<u8>),
    AudioEnd,
    AudioAbort,
}

#[async_trait]
pub trait AudioClipPublisher: Send + Sync + 'static {
    fn create_stream_clip(&self, sample_rate: u32) -> (String, String);
    async fn push_pcm_chunk(&self, clip_id: &str, pcm16: Vec<u8>);
    async fn finish_clip(&self, clip_id: &str);
    async fn abort_clip(&self, clip_id: &str);
    fn create_static_wav_clip(&self, pcm16: &[u8], sample_rate: u32) -> (String, String);
}

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
pub type MediaCommandCallback =
    Arc<dyn Fn(LocalCommandMatch) -> BoxFuture<bool> + Send + Sync>;
pub type DuckingCallback = Arc<dyn Fn(bool) -> BoxFuture<()> + Send + Sync>;
pub type EarconCallback = Arc<dyn Fn(String) -> BoxFuture<()> + Send + Sync>;
pub type BgApprovalRequestCallback =
    Arc<dyn Fn(String, String, String) -> BoxFuture<bool> + Send + Sync>;
pub type BgApprovalResolvedCallback =
    Arc<dyn Fn(String, bool) -> BoxFuture<()> + Send + Sync>;

/// Where voice audio for a turn, delegation, or background task is allowed to play.
///
/// Requests that originated outside Station 2 (Web Live Voice, Web Chat, Web Push-to-Talk)
/// must never fall back to the Station 2 speaker if the originating client disconnects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResponseAudioTarget {
    /// Originated from Station 2 (or explicit station announce).
    Station,
    /// Originated from a specific Web Live Voice WebSocket session (`session_id`).
    /// Audio plays only while that exact session is still connected; otherwise nowhere.
    WebLive(u64),
    /// Silent / text-only / HTTP-returned audio (Web Chat, Web Push-to-Talk). Never plays on Station 2.
    None,
}

/// Delay before speaking a short Russian hold cue while `engram_voice` is still in `THINKING`.
const THINKING_HOLD_FEEDBACK_DELAY: Duration = Duration::from_secs(4);
/// Hard cap for a single interactive `engram_voice` turn before aborting `voice_main`.
const INTERACTIVE_TURN_TIMEOUT: Duration = Duration::from_secs(25);
const THINKING_HOLD_PHRASE_RU: &str = "Секунду…";
const INTERACTIVE_TURN_TIMEOUT_PHRASE_RU: &str =
    "Извини, ответ занял слишком много времени. Попробуй ещё раз.";

const VOICE_THREAD_COMPACT_TIMEOUT_SEC: u64 = 90;
/// Grace window keeping Station 2's mic stream open during early `Thinking` before `first_token_seen`.
const EARLY_THINKING_STT_GRACE_MS: u64 = 1_500;
/// Maximum age for merging an interrupted early-`Thinking` prefix with continued speech.
const INTERRUPTED_THINKING_MERGE_MAX_AGE: Duration = Duration::from_secs(8);
/// ~320 ms @ 16 kHz mono PCM16 rolling pre-roll retained while listening for resumed speech in early `Thinking`.
const EARLY_THINKING_PREROLL_MAX_BYTES: usize = 10_240;
/// Short post-delegation follow-up window right after delegation ack when Station media is silent.
const POST_DELEGATION_FOLLOWUP_SEC: f32 = 3.0;

#[derive(Debug, Clone, PartialEq, Eq)]
struct VoiceThreadSettings {
    playback_mode: MediaPlaybackMode,
    browser_music_service: crate::config::BrowserMusicService,
    pipeline_mode: VoicePipelineMode,
    working_model: String,
    interactive_effort: String,
    reasoning_summary: String,
}

#[derive(Debug, Clone)]
struct PendingDelegationTurn {
    user_text: String,
    turn_id: String,
    user_created_at_ms: i64,
    user_msg_id: Option<String>,
}

fn make_thread_title_preview(raw: &str) -> Option<String> {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    if collapsed.chars().count() <= 64 {
        Some(collapsed)
    } else {
        let mut s: String = collapsed.chars().take(63).collect();
        s.push('…');
        Some(s)
    }
}

fn thread_row_to_voice_record(row: &ThreadRow) -> Option<VoiceThreadRecord> {
    let sid = row.opencode_session_id.as_deref()?.trim();
    if sid.is_empty() {
        return None;
    }
    Some(VoiceThreadRecord {
        thread_id: sid.to_string(),
        created_at_epoch_sec: Some(row.created_at_ms / 1000),
        turn_count: row.dialogue_turns,
        turns_since_compact: row.turns_since_compact,
        last_input_tokens: row.last_input_tokens,
        compaction_count: row.compaction_count,
        last_compacted_at_epoch_sec: row.last_compacted_at_ms.map(|ms| ms / 1000),
    })
}

fn handoff_block_from_thread(thread: &ThreadRow) -> Option<String> {
    let raw = thread.handoff_json.as_deref()?;
    let handoff: PreviousSessionHandoff = serde_json::from_str(raw).ok()?;
    let block = handoff.render_prompt_block();
    if block.trim().is_empty() {
        None
    } else {
        Some(block)
    }
}

struct FsmInner {
    state: FsmState,
    idle_since: Instant,
    turn_seq: u64,
    session_id: Uuid,
    active_thread: Option<ThreadRow>,
    voice_thread_id: Option<String>,
    voice_thread_meta: Option<VoiceThreadRecord>,
    voice_thread_settings: Option<VoiceThreadSettings>,
    voice_thread_compacting: bool,
    voice_thread_compact_turn_pending: bool,
    voice_thread_compact_started_at: Option<Instant>,
    idle_coordinator_task: Option<JoinHandle<()>>,
    idle_coordinator_gen: u64,
    realtime_idle_anchor: Instant,
    current_turn_channel: &'static str,
    pending_user_msg: Option<(String, i64)>,
    pending_delegation_user: Option<PendingDelegationTurn>,
    realtime_user_ts_ms: Option<i64>,
    realtime_user_msg_id: Option<String>,
    active_turn_id: Option<String>,
    active_opencode_turn_epoch: Option<u64>,
    active_opencode_seen_ids: Vec<String>,
    aborted_opencode_turn_ids: VecDeque<String>,
    active_clip_id: Option<String>,
    active_approval_id: Option<String>,
    bg_approval_target: Option<ResponseAudioTarget>,
    turn_completed: bool,
    audio_buffer: Vec<u8>,
    utterance_finalized: bool,
    local_vad_speech_active: bool,
    utterance_started_at: Option<Instant>,
    response_started_at: Option<Instant>,
    llm_started_at: Option<Instant>,
    pending_stt_ms: Option<f64>,
    current_turn_stt_ms: Option<f64>,
    current_turn_llm_ms: Option<f64>,
    current_turn_delegation_ms: Option<f64>,
    first_token_seen: bool,
    first_audio_seen: bool,
    chunker: SentenceChunker,
    phrase_tx: Option<mpsc::UnboundedSender<Option<SpeechChunk>>>,
    assistant_full_text: String,
    current_turn_user_text: Option<String>,
    current_turn_reasoning: Vec<String>,
    current_turn_tools: Vec<ToolCallSummary>,
    current_item_has_deltas: bool,
    voice_front_new_round: bool,
    tts_worker_task: Option<JoinHandle<()>>,
    voice_front_task: Option<JoinHandle<()>>,
    announce_task: Option<JoinHandle<()>>,
    turn_guard_task: Option<JoinHandle<()>>,
    followup_task: Option<JoinHandle<()>>,
    process_audio_task: Option<JoinHandle<()>>,
    ducked: bool,
    bg_approval_request: Option<BgApprovalRequestCallback>,
    bg_approval_resolved: Option<BgApprovalResolvedCallback>,
    realtime_session: Option<Arc<RealtimeWsSession>>,
    realtime_event_task: Option<JoinHandle<()>>,
    realtime_connect_task: Option<JoinHandle<()>>,
    realtime_reconnect_task: Option<JoinHandle<()>>,
    realtime_connecting: bool,
    realtime_pending_audio: VecDeque<Vec<u8>>,
    realtime_reconnect_attempts: u32,
    realtime_reconnect_pending: bool,
    realtime_ignore_audio_until: Option<Instant>,
    realtime_suppress_until_turn_done: bool,
    realtime_stale_response_in_flight: bool,
    realtime_connected: bool,
    realtime_connected_at: Option<Instant>,
    realtime_consecutive_no_response: u32,
    realtime_turn_active: bool,
    realtime_local_fallback_active: bool,
    realtime_response_started: bool,
    realtime_speech_detected: bool,
    realtime_last_speech_at: Option<Instant>,
    /// Last non-empty user transcript delta/done of a realtime turn (response-stall watchdog).
    realtime_transcript_activity_at: Option<Instant>,
    realtime_user_transcript_done: bool,
    realtime_speech_gate: RealtimeSpeechGate,
    realtime_audio_frames: u64,
    realtime_raw_peak: u16,
    realtime_watchdog_task: Option<JoinHandle<()>>,
    realtime_user_transcript: String,
    realtime_user_recorded: bool,
    realtime_local_cmd_handled: bool,
    realtime_delegation_in_flight: bool,
    realtime_active_delegation_ids: HashSet<String>,
    realtime_delegation_started_at: Option<Instant>,
    realtime_delegation_completed_at: Option<Instant>,
    realtime_turn_delegated: bool,
    realtime_proactive_allowed_until: Option<Instant>,
    realtime_filler_turn: bool,
    realtime_delegation_target: ResponseAudioTarget,
    realtime_session_gen: u64,
    policy: DialogueContinuationPolicy,
    session_state: DialogueSessionState,
    directive_filter: DialogueDirectiveFilter,
    choice_filter: ChoiceBlockFilter,
    current_turn_native_choices: Option<TranscriptChoices>,
    current_turn_speak: bool,
    turn_audio_target: ResponseAudioTarget,
    last_user_audio_target: ResponseAudioTarget,
    web_reply_waiter: Option<tokio::sync::oneshot::Sender<Result<String, String>>>,
    web_live_tx: Option<mpsc::UnboundedSender<WebVoiceOutEvent>>,
    web_live_session_id: Option<u64>,
    web_live_next_id: u64,
    web_playback_done_tx: Option<tokio::sync::oneshot::Sender<bool>>,
    web_ptt_held: bool,
    web_ptt_deferred_finalize: bool,
    station_stt_end_sent: bool,
    station_stt_deferred_pending: bool,
    station_stt_grace_gen: u64,
    thinking_stt_grace_task: Option<JoinHandle<()>>,
    thinking_continuation_vad_session: Option<Uuid>,
    thinking_continuation_buf: Vec<u8>,
    pending_thinking_audio: Option<Vec<u8>>,
    current_turn_user_msg_id: Option<String>,
    /// `(prefix, timestamp, transcript_id, can_reuse_db_id)` preserved across early-`Thinking` interruption.
    interrupted_thinking_prefix: Option<(String, Instant, Option<String>, bool)>,
    deferred_db_user_msg: Option<(NewMessage, ThreadCounterBump)>,
    superseded_user_msg_ids: VecDeque<String>,
    voice_front_delegated: bool,
    post_delegation_followup: bool,
    current_llm_directive: Option<LlmDirective>,
    current_user_act: UserDialogueAct,
    current_is_local_command: bool,
    followup_started_at: Option<Instant>,
    followup_window_sec: f32,
    came_from_followup: bool,
    last_audio_duration_ms: u32,
    last_audio_rms: f32,
    completed_realtime_turn: Option<CompletedTurnContext>,
    last_realtime_turn_done: Option<(u64, String)>,
}

impl FsmInner {
    fn accepts_opencode_turn_event(&mut self, incoming_turn_id: Option<&str>) -> bool {
        if self.active_opencode_turn_epoch != Some(self.turn_seq) || self.turn_completed {
            return false;
        }
        if let Some(incoming) = incoming_turn_id.map(str::trim).filter(|s| !s.is_empty()) {
            // OpenCode v2.6.7 returns user messageID from POST /prompt while SSE emits assistant
            // messageID(s), so scope by active session + turn_seq epoch and reject only aborted IDs.
            if self.active_turn_id.as_deref() != Some(incoming)
                && self.aborted_opencode_turn_ids.iter().any(|id| id == incoming)
            {
                return false;
            }
            if !self.active_opencode_seen_ids.iter().any(|id| id == incoming) {
                self.active_opencode_seen_ids.push(incoming.to_string());
            }
        }
        true
    }

    fn retire_aborted_opencode_turn_ids(&mut self, active_turn_id: Option<&str>) {
        let mut to_retire = std::mem::take(&mut self.active_opencode_seen_ids);
        if let Some(tid) = active_turn_id.map(str::trim).filter(|s| !s.is_empty()) {
            if !to_retire.iter().any(|id| id == tid) {
                to_retire.push(tid.to_string());
            }
        }
        for id in to_retire {
            if !self.aborted_opencode_turn_ids.iter().any(|prev| prev == &id) {
                if self.aborted_opencode_turn_ids.len() >= 32 {
                    self.aborted_opencode_turn_ids.pop_front();
                }
                self.aborted_opencode_turn_ids.push_back(id);
            }
        }
    }
}

struct CachedHoldCue {
    voice_signature: String,
    audio: crate::ml_client::TtsAudio,
}

fn hold_cue_voice_signature(cfg: &VoiceConfig, sample_rate: u32) -> String {
    format!(
        "{}:{}:{}:{}:{:.3}:{}",
        cfg.tts_engine,
        cfg.tts_voice,
        cfg.tts_speaker,
        sample_rate,
        cfg.tts_speed,
        cfg.tts_steps
    )
}

struct FsmStateMirror {
    state: FsmState,
    idle_since: Instant,
    web_live_active: bool,
    web_live_speech_active: bool,
    quiet_listening_since: Instant,
}

pub struct DialogueFsm {
    config: DialogueConfig,
    dialogue_settings: Arc<std::sync::RwLock<DialogueRuntimeSettings>>,
    voice_config: Arc<Mutex<VoiceConfig>>,
    memory_config: Arc<Mutex<Option<MemoryConfig>>>,
    db: Arc<std::sync::RwLock<Option<Arc<ConversationDb>>>>,
    memory_consolidator: Arc<std::sync::RwLock<Option<Arc<MemoryConsolidator>>>>,
    skills_dir: Arc<std::sync::RwLock<PathBuf>>,
    history_archiver: Arc<std::sync::RwLock<HistoryArchiver>>,
    phone_notifier: Arc<std::sync::RwLock<Option<Arc<dyn crate::notify::PhoneNotifier>>>>,
    admin_ui_url: Arc<std::sync::RwLock<Option<String>>>,
    task_manager: Arc<std::sync::RwLock<Option<Arc<BackgroundTaskManager>>>>,
    voice_front: Arc<std::sync::RwLock<Option<Arc<VoiceFrontClient>>>>,
    state_store: StateStore,
    ml: Arc<dyn MlBackend>,
    opencode: Arc<OpenCodeClient>,
    station: Arc<dyn StationBridge>,
    audio_publisher: Arc<dyn AudioClipPublisher>,
    on_local_media_command: Option<MediaCommandCallback>,
    on_ducking: Option<DuckingCallback>,
    on_earcon: Option<EarconCallback>,
    streaming_single_http: bool,
    inner: Arc<Mutex<FsmInner>>,
    state_mirror: Arc<std::sync::RwLock<FsmStateMirror>>,
    turn_seq_mirror: Arc<AtomicU64>,
    hold_cue_active: Arc<AtomicBool>,
    hold_cue_notify: Arc<tokio::sync::Notify>,
    hold_cue_cache: Arc<Mutex<Option<CachedHoldCue>>>,
    turn_guard_notify: Arc<tokio::sync::Notify>,
    wake_lock: Mutex<()>,
    thread_init_lock: Mutex<()>,
    db_thread_lock: Mutex<()>,
    db_user_flush_lock: Mutex<()>,
    last_retention_prune: Arc<Mutex<Option<Instant>>>,
    self_ref: std::sync::OnceLock<std::sync::Weak<DialogueFsm>>,
}

impl DialogueFsm {
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        config: DialogueConfig,
        state_store: StateStore,
        ml: Arc<dyn MlBackend>,
        opencode: Arc<OpenCodeClient>,
        station: Arc<dyn StationBridge>,
        audio_publisher: Arc<dyn AudioClipPublisher>,
        on_local_media_command: Option<MediaCommandCallback>,
        on_ducking: Option<DuckingCallback>,
        on_earcon: Option<EarconCallback>,
        streaming_single_http: bool,
    ) -> Arc<Self> {
        let now = Instant::now();
        let initial_settings = DialogueRuntimeSettings::from_dialogue_config(&config);
        let initial_policy = Self::policy_from_settings(&initial_settings);
        let fsm = Arc::new(Self {
            config: config.clone(),
            dialogue_settings: Arc::new(std::sync::RwLock::new(initial_settings)),
            voice_config: Arc::new(Mutex::new(VoiceConfig::default())),
            memory_config: Arc::new(Mutex::new(None)),
            db: Arc::new(std::sync::RwLock::new(None)),
            memory_consolidator: Arc::new(std::sync::RwLock::new(None)),
            skills_dir: Arc::new(std::sync::RwLock::new(PathBuf::from("/var/lib/engram/skills"))),
            history_archiver: Arc::new(std::sync::RwLock::new(HistoryArchiver::noop())),
            phone_notifier: Arc::new(std::sync::RwLock::new(None)),
            admin_ui_url: Arc::new(std::sync::RwLock::new(None)),
            task_manager: Arc::new(std::sync::RwLock::new(None)),
            voice_front: Arc::new(std::sync::RwLock::new(None)),
            state_store,
            ml,
            opencode: Arc::clone(&opencode),
            station,
            audio_publisher,
            on_local_media_command,
            on_ducking,
            on_earcon,
            streaming_single_http,
            inner: Arc::new(Mutex::new(FsmInner {
                state: FsmState::Idle,
                idle_since: now,
                turn_seq: 0,
                session_id: Uuid::new_v4(),
                active_thread: None,
                voice_thread_id: None,
                voice_thread_meta: None,
                voice_thread_settings: None,
                voice_thread_compacting: false,
                voice_thread_compact_turn_pending: false,
                voice_thread_compact_started_at: None,
                idle_coordinator_task: None,
                idle_coordinator_gen: 0,
                realtime_idle_anchor: now,
                current_turn_channel: "voice_local",
                pending_user_msg: None,
                pending_delegation_user: None,
                realtime_user_ts_ms: None,
                realtime_user_msg_id: None,
                active_turn_id: None,
                active_opencode_turn_epoch: None,
                active_opencode_seen_ids: Vec::new(),
                aborted_opencode_turn_ids: VecDeque::new(),
                active_clip_id: None,
                active_approval_id: None,
                bg_approval_target: None,
                turn_completed: false,
                audio_buffer: Vec::new(),
                utterance_finalized: false,
                local_vad_speech_active: false,
                utterance_started_at: None,
                response_started_at: None,
                llm_started_at: None,
                pending_stt_ms: None,
                current_turn_stt_ms: None,
                current_turn_llm_ms: None,
                current_turn_delegation_ms: None,
                first_token_seen: false,
                first_audio_seen: false,
                chunker: SentenceChunker::default(),
                phrase_tx: None,
                assistant_full_text: String::new(),
                current_turn_user_text: None,
                current_turn_reasoning: Vec::new(),
                current_turn_tools: Vec::new(),
                current_item_has_deltas: false,
                voice_front_new_round: false,
                tts_worker_task: None,
                voice_front_task: None,
                announce_task: None,
                turn_guard_task: None,
                followup_task: None,
                process_audio_task: None,
                ducked: false,
                bg_approval_request: None,
                bg_approval_resolved: None,
                realtime_session: None,
                realtime_event_task: None,
                realtime_connect_task: None,
                realtime_reconnect_task: None,
                realtime_connecting: false,
                realtime_pending_audio: VecDeque::new(),
                realtime_reconnect_attempts: 0,
                realtime_reconnect_pending: false,
                realtime_ignore_audio_until: None,
                realtime_suppress_until_turn_done: false,
                realtime_stale_response_in_flight: false,
                realtime_connected: false,
                realtime_connected_at: None,
                realtime_consecutive_no_response: 0,
                realtime_turn_active: false,
                realtime_local_fallback_active: false,
                realtime_response_started: false,
                realtime_speech_detected: false,
                realtime_last_speech_at: None,
                realtime_transcript_activity_at: None,
                realtime_user_transcript_done: false,
                realtime_speech_gate: RealtimeSpeechGate::default(),
                realtime_audio_frames: 0,
                realtime_raw_peak: 0,
                realtime_watchdog_task: None,
                realtime_user_transcript: String::new(),
                realtime_user_recorded: false,
                realtime_local_cmd_handled: false,
                realtime_delegation_in_flight: false,
                realtime_active_delegation_ids: HashSet::new(),
                realtime_delegation_started_at: None,
                realtime_delegation_completed_at: None,
                realtime_turn_delegated: false,
                realtime_proactive_allowed_until: None,
                realtime_filler_turn: false,
                realtime_delegation_target: ResponseAudioTarget::Station,
                realtime_session_gen: 0,
                policy: initial_policy,
                session_state: DialogueSessionState::default(),
                directive_filter: DialogueDirectiveFilter::new(),
                choice_filter: ChoiceBlockFilter::new(),
                current_turn_native_choices: None,
                current_turn_speak: true,
                turn_audio_target: ResponseAudioTarget::Station,
                last_user_audio_target: ResponseAudioTarget::Station,
                web_reply_waiter: None,
                web_live_tx: None,
                web_live_session_id: None,
                web_live_next_id: 0,
                web_playback_done_tx: None,
                web_ptt_held: false,
                web_ptt_deferred_finalize: false,
                station_stt_end_sent: true,
                station_stt_deferred_pending: false,
                station_stt_grace_gen: 0,
                thinking_stt_grace_task: None,
                thinking_continuation_vad_session: None,
                thinking_continuation_buf: Vec::new(),
                pending_thinking_audio: None,
                current_turn_user_msg_id: None,
                interrupted_thinking_prefix: None,
                deferred_db_user_msg: None,
                superseded_user_msg_ids: VecDeque::new(),
                voice_front_delegated: false,
                post_delegation_followup: false,
                current_llm_directive: None,
                current_user_act: UserDialogueAct::ConversationalOrConfirmation,
                current_is_local_command: false,
                followup_started_at: None,
                followup_window_sec: initial_settings.follow_up_base_sec,
                came_from_followup: false,
                last_audio_duration_ms: 0,
                last_audio_rms: 0.0,
                completed_realtime_turn: None,
                last_realtime_turn_done: None,
            })),
            state_mirror: Arc::new(std::sync::RwLock::new(FsmStateMirror {
                state: FsmState::Idle,
                idle_since: now,
                web_live_active: false,
                web_live_speech_active: false,
                quiet_listening_since: now,
            })),
            turn_seq_mirror: Arc::new(AtomicU64::new(0)),
            hold_cue_active: Arc::new(AtomicBool::new(false)),
            hold_cue_notify: Arc::new(tokio::sync::Notify::new()),
            hold_cue_cache: Arc::new(Mutex::new(None)),
            turn_guard_notify: Arc::new(tokio::sync::Notify::new()),
            wake_lock: Mutex::new(()),
            thread_init_lock: Mutex::new(()),
            db_thread_lock: Mutex::new(()),
            db_user_flush_lock: Mutex::new(()),
            last_retention_prune: Arc::new(Mutex::new(None)),
            self_ref: std::sync::OnceLock::new(),
        });
        let _ = fsm.self_ref.set(Arc::downgrade(&fsm));

        let f1 = Arc::clone(&fsm);
        opencode
            .on_agent_delta(Arc::new(move |tid, turn_id, delta| {
                let f = Arc::clone(&f1);
                Box::pin(async move {
                    f.on_opencode_delta(&tid, turn_id.as_deref(), &delta).await;
                })
            }))
            .await;

        let f1b = Arc::clone(&fsm);
        opencode
            .on_agent_message_completed(Arc::new(move |tid, turn_id, text| {
                let f = Arc::clone(&f1b);
                Box::pin(async move {
                    f.on_opencode_agent_message_completed(&tid, turn_id.as_deref(), text.as_deref())
                        .await;
                })
            }))
            .await;

        let f1c = Arc::clone(&fsm);
        opencode
            .on_agent_choices(Arc::new(move |tid, turn_id, choices| {
                let f = Arc::clone(&f1c);
                Box::pin(async move {
                    f.on_opencode_agent_choices(&tid, turn_id.as_deref(), choices)
                        .await;
                })
            }))
            .await;

        let f2 = Arc::clone(&fsm);
        opencode
            .on_turn_completed(Arc::new(move |tid, turn_id, params| {
                let f = Arc::clone(&f2);
                Box::pin(async move {
                    f.on_opencode_turn_completed(&tid, turn_id.as_deref(), &params)
                        .await;
                })
            }))
            .await;

        let f3 = Arc::clone(&fsm);
        opencode
            .on_tool_progress(Arc::new(move |tid, turn_id, label| {
                let f = Arc::clone(&f3);
                Box::pin(async move {
                    f.on_opencode_tool_progress(&tid, turn_id.as_deref(), &label)
                        .await;
                })
            }))
            .await;

        let f4 = Arc::clone(&fsm);
        opencode
            .set_approval_handler(
                Arc::new(move |req| {
                    let f = Arc::clone(&f4);
                    Box::pin(async move { f.handle_approval_request(req).await })
                }),
                Some(config.approval_timeout_sec),
            )
            .await;

        let f4b = Arc::clone(&fsm);
        opencode
            .set_user_input_handler(Arc::new(move |req| {
                let f = Arc::clone(&f4b);
                Box::pin(async move { f.handle_user_input_request(req).await })
            }))
            .await;

        let f5 = Arc::clone(&fsm);
        opencode
            .on_disconnected(Arc::new(move |reason| {
                let f = Arc::clone(&f5);
                Box::pin(async move {
                    f.on_opencode_disconnected(&reason).await;
                })
            }))
            .await;

        let f6 = Arc::clone(&fsm);
        opencode
            .on_reasoning_completed(Arc::new(move |tid, turn_id, summary| {
                let f = Arc::clone(&f6);
                Box::pin(async move {
                    f.on_opencode_reasoning_completed(&tid, turn_id.as_deref(), &summary)
                        .await;
                })
            }))
            .await;

        let f7 = Arc::clone(&fsm);
        opencode
            .on_tool_completed(Arc::new(move |tid, turn_id, name, summary| {
                let f = Arc::clone(&f7);
                Box::pin(async move {
                    f.on_opencode_tool_completed(&tid, turn_id.as_deref(), &name, &summary)
                        .await;
                })
            }))
            .await;

        let f8 = Arc::clone(&fsm);
        opencode
            .on_turn_started(Arc::new(move |tid, turn_id| {
                let f = Arc::clone(&f8);
                Box::pin(async move {
                    f.on_opencode_turn_started(&tid, turn_id.as_deref()).await;
                })
            }))
            .await;

        let f9 = Arc::clone(&fsm);
        opencode
            .on_item_started(Arc::new(move |tid, turn_id, item| {
                let f = Arc::clone(&f9);
                Box::pin(async move {
                    f.on_opencode_item_started(&tid, turn_id.as_deref(), &item)
                        .await;
                })
            }))
            .await;

        let f10 = Arc::clone(&fsm);
        opencode
            .on_reasoning_delta(Arc::new(move |tid, turn_id, delta| {
                let f = Arc::clone(&f10);
                Box::pin(async move {
                    f.on_opencode_reasoning_delta(&tid, turn_id.as_deref(), &delta)
                        .await;
                })
            }))
            .await;

        let f11 = Arc::clone(&fsm);
        opencode
            .on_token_usage(Arc::new(move |tid, _turn_id, usage| {
                let f = Arc::clone(&f11);
                Box::pin(async move {
                    f.on_opencode_token_usage(&tid, usage).await;
                })
            }))
            .await;

        let f12 = Arc::clone(&fsm);
        opencode
            .on_session_compacted(Arc::new(move |tid, _turn_id| {
                let f = Arc::clone(&f12);
                Box::pin(async move {
                    f.on_opencode_session_compacted(&tid).await;
                })
            }))
            .await;

        let f13 = Arc::clone(&fsm);
        opencode
            .on_tool_call_event(Arc::new(move |tid, turn_id, ev| {
                let f = Arc::clone(&f13);
                Box::pin(async move {
                    f.on_opencode_tool_call_event(&tid, turn_id.as_deref(), ev)
                        .await;
                })
            }))
            .await;

        fsm
    }

    pub async fn set_background_approval_hooks(
        &self,
        on_request: Option<BgApprovalRequestCallback>,
        on_resolved: Option<BgApprovalResolvedCallback>,
    ) {
        let mut g = self.inner.lock().await;
        if on_request.is_some() {
            g.bg_approval_request = on_request;
        }
        if on_resolved.is_some() {
            g.bg_approval_resolved = on_resolved;
        }
    }

    pub async fn configure_voice(&self, voice: VoiceConfig) {
        let mode_str = voice.pipeline_mode.as_str().to_string();
        let rt_voice = voice.realtime_voice.clone();
        let rt_configured = voice.is_realtime_configured();
        let rt_output_gain = voice.realtime_output_gain;
        let norm_tts = voice.tts_normalization.normalizes_tts();
        let chunker_cfg = voice.tts_chunker;
        *self.voice_config.lock().await = voice;
        {
            let mut g = self.inner.lock().await;
            g.chunker.set_normalize(norm_tts);
            g.chunker.set_settings(chunker_cfg);
        }
        self.state_store.update_voice(|v| {
            v.pipeline_mode = mode_str;
            v.realtime_voice = rt_voice;
            v.realtime_configured = rt_configured;
            v.realtime_output_gain = rt_output_gain;
        });
    }

    pub async fn tts_normalization_mode(&self) -> TtsNormalizationMode {
        self.voice_config.lock().await.tts_normalization
    }

    fn format_assistant_chat_text(raw: &str, mode: TtsNormalizationMode) -> String {
        let trimmed = raw.trim();
        if trimmed.is_empty() || !mode.normalizes_chat() {
            return trimmed.to_string();
        }
        // Keep chat display untouched when the reply contains fenced code blocks or pipe tables
        // (TTS strips them, while chat should preserve them intact).
        if crate::dialogue::tts_normalizer::has_fenced_code_or_pipe_table(trimmed) {
            return trimmed.to_string();
        }
        let normalized = crate::dialogue::tts_normalizer::normalize_for_tts(trimmed);
        if normalized.is_empty() {
            trimmed.to_string()
        } else {
            normalized
        }
    }

    pub async fn local_voice_settings(&self) -> VoiceLocalSettings {
        let vc = self.voice_config.lock().await;
        VoiceLocalSettings::from_voice_config(&vc)
    }

    pub async fn realtime_output_gain(&self) -> f32 {
        self.voice_config.lock().await.realtime_output_gain
    }

    pub async fn set_realtime_output_gain(&self, output_gain: f32) -> f32 {
        let clamped = if output_gain.is_finite() {
            output_gain.clamp(
                crate::config::MIN_REALTIME_OUTPUT_GAIN as f32,
                crate::config::MAX_REALTIME_OUTPUT_GAIN as f32,
            )
        } else {
            crate::config::DEFAULT_REALTIME_OUTPUT_GAIN
        };
        self.voice_config.lock().await.realtime_output_gain = clamped;
        if let Some(sess) = self.inner.lock().await.realtime_session.clone() {
            sess.set_output_gain(clamped);
        }
        self.state_store.update_voice(|v| {
            v.realtime_output_gain = clamped;
        });
        clamped
    }

    pub fn ml_backend(&self) -> Arc<dyn MlBackend> {
        Arc::clone(&self.ml)
    }

    pub async fn update_local_voice_settings(&self, next: &VoiceLocalSettings) -> bool {
        let restart_required = {
            let mut vc = self.voice_config.lock().await;
            let prev = VoiceLocalSettings::from_voice_config(&vc);
            let restart_required = prev.stt_or_tts_changed(next);
            next.apply_to_voice_config(&mut vc);
            restart_required
        };
        {
            let mut g = self.inner.lock().await;
            g.chunker
                .set_normalize(next.tts.normalization.normalizes_tts());
            g.chunker.set_settings(next.tts.chunker);
        }
        restart_required
    }

    /// Update the Alibaba Cloud Realtime API key at runtime. Shuts down any active
    /// Realtime WS session, and coerces pipeline mode back to `Local` if the key is cleared.
    /// Returns `true` if pipeline mode was coerced from `Realtime` to `Local`.
    pub async fn set_realtime_api_key(&self, api_key: String) -> bool {
        let trimmed = api_key.trim().to_string();
        let configured = !trimmed.is_empty();
        let coerced_to_local = {
            let mut vc = self.voice_config.lock().await;
            vc.realtime_api_key = SecretString::secret(trimmed);
            if !configured && vc.pipeline_mode == VoicePipelineMode::Realtime {
                vc.pipeline_mode = VoicePipelineMode::Local;
                true
            } else {
                false
            }
        };
        self.shutdown_realtime(None).await;
        self.state_store.update_voice(|v| {
            v.realtime_configured = configured;
            if coerced_to_local {
                v.pipeline_mode = VoicePipelineMode::Local.as_str().to_string();
                v.realtime_status = "inactive".to_string();
                v.realtime_last_fallback_reason = None;
            }
        });
        coerced_to_local
    }

    pub async fn configure_memory(&self, memory_cfg: MemoryConfig, archiver: HistoryArchiver) {
        *self.memory_config.lock().await = Some(memory_cfg);
        *self.history_archiver.write().unwrap() = archiver;
    }

    pub async fn configure_db(&self, db: Arc<ConversationDb>) {
        *self.db.write().unwrap() = Some(Arc::clone(&db));
        if let Ok(Some(row)) = db.get_active_thread().await {
            let mut g = self.inner.lock().await;
            g.active_thread = Some(row.clone());
            if g.voice_thread_meta.is_none() {
                g.voice_thread_meta = thread_row_to_voice_record(&row);
            }
        }
    }

    pub fn configure_memory_consolidator(&self, consolidator: Arc<MemoryConsolidator>) {
        *self.memory_consolidator.write().unwrap() = Some(consolidator);
    }

    pub fn db(&self) -> Option<Arc<ConversationDb>> {
        self.db.read().unwrap().clone()
    }

    pub async fn active_thread_row(&self) -> Option<ThreadRow> {
        if let Some(db) = self.db() {
            if let Ok(Some(row)) = db.get_active_thread().await {
                self.inner.lock().await.active_thread = Some(row.clone());
                return Some(row);
            }
        }
        self.inner.lock().await.active_thread.clone()
    }

    async fn ensure_active_db_thread(&self) -> Option<ThreadRow> {
        let db = self.db()?;
        if let Some(cached) = self.inner.lock().await.active_thread.clone() {
            if cached.status == "active" {
                return Some(cached);
            }
        }
        let _lock = self.db_thread_lock.lock().await;
        if let Some(cached) = self.inner.lock().await.active_thread.clone() {
            if cached.status == "active" {
                return Some(cached);
            }
        }
        match db.get_active_thread().await {
            Ok(Some(row)) => {
                self.inner.lock().await.active_thread = Some(row.clone());
                Some(row)
            }
            Ok(None) => {
                let now_ms = chrono::Utc::now().timestamp_millis();
                match db.create_thread(NewThread::new(now_ms)).await {
                    Ok(row) => {
                        self.inner.lock().await.active_thread = Some(row.clone());
                        Some(row)
                    }
                    Err(err) => {
                        warn!("Failed to create active SQLite dialogue thread: {err}");
                        None
                    }
                }
            }
            Err(err) => {
                warn!("Failed to query active SQLite dialogue thread: {err}");
                None
            }
        }
    }

    /// Persists a non-dialogue message (local command, Tier 2/3 closing ack, approval prompt,
    /// background notification) with `consolidate_eligible = false` and without updating
    /// `dialogue_turns` or `last_user_turn_at_ms`.
    pub async fn record_non_dialogue_message(
        &self,
        role: &str,
        kind: &str,
        channel: &str,
        content: &str,
        task_ref_json: Option<String>,
    ) {
        self.record_non_dialogue_message_with_meta(
            None,
            None,
            role,
            kind,
            channel,
            content,
            task_ref_json,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_non_dialogue_message_with_meta(
        &self,
        id: Option<String>,
        created_at_ms: Option<i64>,
        role: &str,
        kind: &str,
        channel: &str,
        content: &str,
        task_ref_json: Option<String>,
    ) {
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return;
        }
        let Some(db) = self.db() else {
            return;
        };
        let Some(thread) = self.ensure_active_db_thread().await else {
            return;
        };
        let msg = NewMessage {
            id: id.unwrap_or_else(crate::state::new_message_id),
            thread_id: thread.id,
            turn_id: None,
            role: role.to_string(),
            kind: Some(kind.to_string()),
            channel: Some(channel.to_string()),
            content: trimmed.to_string(),
            reasoning_summary: None,
            choices_json: None,
            task_ref_json,
            interrupted: false,
            latency_json: None,
            created_at_ms: created_at_ms.unwrap_or_else(|| chrono::Utc::now().timestamp_millis()),
            consolidate_eligible: false,
        };
        if let Err(err) = db.insert_message(msg, None).await {
            warn!("Failed to persist non-dialogue message ({kind}): {err}");
        }
    }

    async fn archive_turn_if_enabled(&self, entry: HistoryTurnEntry) {
        let enabled = self
            .memory_config
            .lock()
            .await
            .as_ref()
            .is_none_or(|c| c.obsidian_history_enabled);
        if !enabled {
            return;
        }
        let archiver = self.history_archiver.read().unwrap().clone();
        if archiver.is_enabled() {
            archiver.record_turn(entry);
        }
    }

    pub fn configure_skills_dir(&self, skills_dir: PathBuf) {
        *self.skills_dir.write().unwrap() = skills_dir;
    }

    pub fn set_task_manager(&self, mgr: Arc<BackgroundTaskManager>) {
        let vf_ref = Arc::clone(&self.voice_front);
        // Derive dynamically so live credential updates via Web UI toggle suppression immediately.
        mgr.set_suppress_task_event_fn(Some(Arc::new(move || {
            vf_ref
                .read()
                .unwrap()
                .as_ref()
                .is_some_and(|vf| vf.is_enabled())
        })));
        if let Some(weak) = self.self_ref.get().cloned() {
            mgr.set_active_count_changed(Some(Arc::new(move |_count| {
                if let Some(this) = weak.upgrade() {
                    tokio::spawn(async move {
                        this.sync_background_work_led().await;
                    });
                }
            })));
        }
        *self.task_manager.write().unwrap() = Some(mgr);
    }

    pub async fn sync_background_work_led(&self) {
        let active_workers = self
            .task_manager
            .read()
            .unwrap()
            .as_ref()
            .map(|tm| tm.active_worker_count())
            .unwrap_or(0);
        let voice_busy = {
            let mirror = self.state_mirror.read().unwrap();
            mirror.state != FsmState::Idle && !mirror.web_live_active
        };
        self.station
            .sync_background_work_led(active_workers, voice_busy)
            .await;
    }

    pub fn set_voice_front(&self, client: Arc<VoiceFrontClient>) {
        *self.voice_front.write().unwrap() = Some(client);
    }

    pub fn voice_front(&self) -> Option<Arc<VoiceFrontClient>> {
        self.voice_front.read().unwrap().clone()
    }

    fn active_voice_front(&self) -> Option<Arc<VoiceFrontClient>> {
        self.voice_front
            .read()
            .unwrap()
            .clone()
            .filter(|vf| vf.is_enabled())
    }

    pub fn is_voice_front_enabled(&self) -> bool {
        self.active_voice_front().is_some()
    }

    pub fn configure_phone_notifier(
        &self,
        notifier: Arc<dyn crate::notify::PhoneNotifier>,
        admin_ui_url: Option<String>,
    ) {
        *self.phone_notifier.write().unwrap() = Some(notifier);
        *self.admin_ui_url.write().unwrap() = admin_ui_url;
    }

    fn notify_choice_to_phone(&self, question: Option<&str>, options: Vec<String>) {
        let notifier_opt = self.phone_notifier.read().unwrap().clone();
        let Some(notifier) = notifier_opt else {
            return;
        };
        if !notifier.is_configured() {
            return;
        }
        let admin_url = self.admin_ui_url.read().unwrap().clone();
        let msg = crate::notify::format_choice_phone_notification(
            question,
            &options,
            admin_url.as_deref(),
        );
        tokio::spawn(async move {
            if let Err(err) = notifier.send(&msg).await {
                warn!("Failed to send choice notification to phone: {err}");
            }
        });
    }

    pub fn opencode_client(&self) -> &Arc<OpenCodeClient> {
        &self.opencode
    }

    pub async fn is_realtime_active(&self) -> bool {
        let g = self.inner.lock().await;
        Self::has_active_realtime_locked(&g)
    }

    pub async fn pipeline_mode(&self) -> VoicePipelineMode {
        self.voice_config.lock().await.pipeline_mode
    }

    pub async fn set_pipeline_mode(&self, mode: VoicePipelineMode) {
        {
            let mut vc = self.voice_config.lock().await;
            vc.pipeline_mode = mode;
        }
        self.state_store.update_voice(|v| {
            v.pipeline_mode = mode.as_str().to_string();
            if mode == VoicePipelineMode::Local {
                v.realtime_status = "inactive".to_string();
                v.realtime_last_fallback_reason = None;
            } else {
                if v.realtime_status != "connected" && v.realtime_status != "connecting" {
                    v.realtime_status = "inactive".to_string();
                }
                v.realtime_last_fallback_reason = None;
            }
        });
        if mode == VoicePipelineMode::Local {
            self.inner.lock().await.realtime_reconnect_pending = false;
            self.shutdown_realtime(None).await;
        }
    }

    pub async fn shutdown_realtime(&self, fallback_reason: Option<&str>) {
        self.shutdown_realtime_inner(
            fallback_reason.map(|r| ("fallback", r)),
            true,
            true,
            true,
        )
        .await;
    }

    fn has_active_realtime_locked(g: &FsmInner) -> bool {
        g.realtime_session
            .as_ref()
            .is_some_and(|s| s.is_alive())
            || g.realtime_event_task
                .as_ref()
                .is_some_and(|h| !h.is_finished())
    }

    fn is_realtime_handling_opencode_locked(g: &FsmInner) -> bool {
        Self::has_active_realtime_locked(g)
            && !g.realtime_local_fallback_active
            && g.phrase_tx.is_none()
            && g.active_turn_id.is_none()
    }

    fn is_local_turn_active_locked(g: &FsmInner) -> bool {
        g.realtime_local_fallback_active
            || g.process_audio_task
                .as_ref()
                .is_some_and(|h| !h.is_finished())
            || g.tts_worker_task
                .as_ref()
                .is_some_and(|h| !h.is_finished())
    }

    fn is_local_opencode_turn_busy_locked(g: &FsmInner) -> bool {
        g.realtime_local_fallback_active
            || g.active_turn_id.is_some()
            || matches!(
                g.state,
                FsmState::Thinking | FsmState::Speaking | FsmState::AwaitingApproval
            )
    }

    fn clear_realtime_pending_audio_locked(g: &FsmInner) {
        if let Some(session) = g.realtime_session.as_ref() {
            session.clear_pending_audio();
        }
    }

    fn record_suppressed_realtime_activity_locked(g: &mut FsmInner, now: Instant) {
        if !g.realtime_stale_response_in_flight {
            let elapsed_ms = g
                .utterance_started_at
                .map(|t| t.elapsed().as_millis() as u64);
            info!(
                turn_seq = g.turn_seq,
                state = g.state.as_str(),
                local_fallback_active = g.realtime_local_fallback_active,
                elapsed_ms = ?elapsed_ms,
                "Realtime WS suppressed late/stale response activity"
            );
        }
        g.realtime_stale_response_in_flight = true;
        g.realtime_suppress_until_turn_done = true;
        let sliding_until = now + Duration::from_secs(REALTIME_STALE_AUDIO_SLIDING_SUPPRESS_SEC);
        g.realtime_ignore_audio_until = Some(match g.realtime_ignore_audio_until {
            Some(prev) if prev > sliding_until => prev,
            _ => sliding_until,
        });
    }

    fn refresh_post_fallback_suppression_locked(g: &mut FsmInner, now: Instant) {
        if g.realtime_suppress_until_turn_done {
            let post_until = now + Duration::from_secs(REALTIME_CLOSING_SUPPRESS_FALLBACK_SEC);
            g.realtime_ignore_audio_until = Some(match g.realtime_ignore_audio_until {
                Some(prev) if prev > post_until => prev,
                _ => post_until,
            });
        }
    }

    fn is_realtime_audio_suppressed_locked(g: &mut FsmInner, now: Instant) -> bool {
        if let Some(until) = g.realtime_ignore_audio_until {
            if now < until {
                return true;
            }
            g.realtime_ignore_audio_until = None;
            g.realtime_suppress_until_turn_done = false;
            g.realtime_stale_response_in_flight = false;
        } else {
            g.realtime_suppress_until_turn_done = false;
            g.realtime_stale_response_in_flight = false;
        }
        false
    }

    async fn after_return_to_idle_realtime(self: &Arc<Self>) {
        let (recycle_stale, schedule_idle, schedule_reconnect) = {
            let mut g = self.inner.lock().await;
            if g.state != FsmState::Idle {
                return;
            }
            let has_active = Self::has_active_realtime_locked(&g);
            if has_active && g.realtime_stale_response_in_flight {
                g.realtime_stale_response_in_flight = false;
                (true, false, true)
            } else if has_active {
                (false, true, false)
            } else if g.realtime_reconnect_pending {
                g.realtime_reconnect_pending = false;
                (false, false, true)
            } else {
                (false, false, false)
            }
        };
        if recycle_stale {
            warn!(
                "Recycling Realtime WS session after stale response overlapped local fallback"
            );
            self.shutdown_realtime_inner(None, true, true, false).await;
            self.maybe_schedule_realtime_reconnect().await;
        } else if schedule_idle {
            self.schedule_realtime_idle_teardown().await;
        } else if schedule_reconnect {
            self.maybe_schedule_realtime_reconnect().await;
        }
    }

    fn can_proactive_from_idle_locked(g: &mut FsmInner, now: Instant) -> bool {
        if g.state != FsmState::Idle || !Self::has_active_realtime_locked(g) {
            return false;
        }
        if g.realtime_delegation_in_flight {
            return true;
        }
        if let Some(until) = g.realtime_proactive_allowed_until {
            if now < until {
                return true;
            }
            g.realtime_proactive_allowed_until = None;
        }
        false
    }

    fn detach_realtime_locked(
        g: &mut FsmInner,
        abort_event_task: bool,
        abort_idle_task: bool,
    ) -> DetachedRealtimeHandles {
        g.realtime_session_gen = g.realtime_session_gen.wrapping_add(1);
        g.realtime_connected = false;
        g.realtime_connecting = false;
        g.realtime_pending_audio.clear();
        g.realtime_ignore_audio_until = None;
        g.realtime_suppress_until_turn_done = false;
        g.realtime_stale_response_in_flight = false;
        g.realtime_connected_at = None;
        g.realtime_consecutive_no_response = 0;
        g.realtime_turn_active = false;
        g.realtime_response_started = false;
        g.realtime_speech_detected = false;
        g.realtime_last_speech_at = None;
        g.realtime_transcript_activity_at = None;
        g.realtime_user_transcript_done = false;
        g.realtime_speech_gate.reset();
        g.realtime_audio_frames = 0;
        g.realtime_raw_peak = 0;
        g.realtime_user_transcript.clear();
        g.realtime_user_recorded = false;
        g.realtime_local_cmd_handled = false;
        g.realtime_delegation_in_flight = false;
        g.realtime_active_delegation_ids.clear();
        g.realtime_delegation_started_at = None;
        g.realtime_delegation_completed_at = None;
        g.realtime_turn_delegated = false;
        g.realtime_proactive_allowed_until = None;
        g.realtime_filler_turn = false;
        g.current_turn_delegation_ms = None;
        g.pending_delegation_user = None;
        g.realtime_user_ts_ms = None;
        g.realtime_user_msg_id = None;
        let event_task = g.realtime_event_task.take();
        let session = g.realtime_session.take();
        let _ = abort_idle_task;
        DetachedRealtimeHandles {
            session,
            event_task: if abort_event_task { event_task } else { None },
            connect_task: g.realtime_connect_task.take(),
            reconnect_task: g.realtime_reconnect_task.take(),
            watchdog_task: g.realtime_watchdog_task.take(),
        }
    }

    async fn finish_detached_realtime_shutdown(
        &self,
        detached: DetachedRealtimeHandles,
        status_reason: Option<(&str, &str)>,
        clear_active_turn: bool,
    ) {
        self.finish_detached_realtime_shutdown_core(detached, status_reason, clear_active_turn)
            .await;
        if self.state() == FsmState::Idle {
            if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade) {
                this.schedule_idle_coordinator().await;
            }
        }
    }

    async fn finish_detached_realtime_shutdown_core(
        &self,
        detached: DetachedRealtimeHandles,
        status_reason: Option<(&str, &str)>,
        clear_active_turn: bool,
    ) {
        abort_join_handle_if_not_current(detached.watchdog_task);
        abort_and_await_if_not_current(detached.connect_task).await;
        abort_and_await_if_not_current(detached.reconnect_task).await;
        abort_and_await_if_not_current(detached.event_task).await;
        if let Some(s) = detached.session {
            s.shutdown().await;
        }
        if clear_active_turn {
            self.state_store.clear_active_turn();
        }
        self.state_store.update_voice(|v| {
            if let Some((status, reason)) = status_reason {
                v.realtime_status = status.to_string();
                v.realtime_last_fallback_reason = Some(reason.to_string());
            } else {
                v.realtime_status = "inactive".to_string();
            }
        });
    }

    async fn shutdown_realtime_inner(
        &self,
        status_reason: Option<(&str, &str)>,
        abort_event_task: bool,
        abort_idle_task: bool,
        clear_active_turn: bool,
    ) {
        let detached = {
            let mut g = self.inner.lock().await;
            Self::detach_realtime_locked(&mut g, abort_event_task, abort_idle_task)
        };
        self.finish_detached_realtime_shutdown(detached, status_reason, clear_active_turn)
            .await;
    }

    #[doc(hidden)]
    pub async fn attach_realtime_event_stream_for_test(
        self: &Arc<Self>,
        event_rx: mpsc::UnboundedReceiver<RealtimeEvent>,
    ) {
        let prev = {
            let mut g = self.inner.lock().await;
            g.realtime_session_gen = g.realtime_session_gen.wrapping_add(1);
            let session_gen = g.realtime_session_gen;
            let this = Arc::clone(self);
            let handle = tokio::spawn(async move {
                this.run_realtime_event_loop(None, event_rx, session_gen)
                    .await;
            });
            g.realtime_event_task.replace(handle)
        };
        abort_join_handle_if_not_current(prev);
    }

    #[doc(hidden)]
    pub async fn attach_realtime_session_for_test(
        self: &Arc<Self>,
        session: Arc<RealtimeWsSession>,
    ) {
        let Some(event_rx) = session.take_event_rx().await else {
            return;
        };
        let (prev_sess, prev_task) = {
            let mut g = self.inner.lock().await;
            g.realtime_session_gen = g.realtime_session_gen.wrapping_add(1);
            let session_gen = g.realtime_session_gen;
            let this = Arc::clone(self);
            let sess_for_task = Arc::clone(&session);
            let handle = tokio::spawn(async move {
                this.run_realtime_event_loop(Some(sess_for_task), event_rx, session_gen)
                    .await;
            });
            (
                g.realtime_session.replace(session),
                g.realtime_event_task.replace(handle),
            )
        };
        abort_join_handle_if_not_current(prev_task);
        if let Some(s) = prev_sess {
            s.shutdown().await;
        }
    }

    #[doc(hidden)]
    pub async fn expire_realtime_audio_suppression_for_test(&self) {
        let mut g = self.inner.lock().await;
        if g.realtime_ignore_audio_until.is_some() {
            g.realtime_ignore_audio_until =
                Some(Instant::now() - Duration::from_secs(1));
        }
    }

    #[doc(hidden)]
    pub async fn is_realtime_turn_active_for_test(&self) -> bool {
        self.inner.lock().await.realtime_turn_active
    }

    #[doc(hidden)]
    pub async fn is_realtime_idle_teardown_scheduled_for_test(&self) -> bool {
        let g = self.inner.lock().await;
        Self::has_active_realtime_locked(&g)
            && g.idle_coordinator_task
                .as_ref()
                .is_some_and(|h| !h.is_finished())
    }

    #[doc(hidden)]
    pub async fn is_realtime_reconnect_scheduled_for_test(&self) -> bool {
        let g = self.inner.lock().await;
        g.realtime_reconnect_task
            .as_ref()
            .is_some_and(|h| !h.is_finished())
    }

    #[doc(hidden)]
    pub async fn realtime_reconnect_attempts_for_test(&self) -> u32 {
        self.inner.lock().await.realtime_reconnect_attempts
    }

    #[doc(hidden)]
    pub async fn begin_realtime_turn_for_test(self: &Arc<Self>, initial_audio: &[u8]) {
        let (rt_input_gain, rt_agc_max_gain, rt_noise_gate_peak) = {
            let vc = self.voice_config.lock().await;
            (
                vc.realtime_input_gain,
                vc.realtime_agc_max_gain,
                vc.realtime_noise_gate_peak,
            )
        };
        {
            let mut g = self.inner.lock().await;
            Self::cancel_followup_locked(&mut g);
            Self::cancel_realtime_watchdog_locked(&mut g);
            Self::cancel_realtime_idle_locked(&mut g);
            self.bump_turn_seq_locked(&mut g);
            g.audio_buffer.clear();
            g.audio_buffer.extend_from_slice(initial_audio);
            g.utterance_finalized = false;
            g.utterance_started_at = Some(Instant::now());
            g.response_started_at = None;
            g.pending_stt_ms = None;
            g.realtime_turn_active = true;
            g.realtime_local_fallback_active = false;
            g.realtime_response_started = false;
            g.realtime_ignore_audio_until = None;
            g.realtime_suppress_until_turn_done = false;
            g.realtime_stale_response_in_flight = false;
            g.realtime_speech_gate.reset();
            let raw_peak = pcm16_frame_peak(initial_audio);
            let effective_gain = realtime_effective_gain(
                raw_peak,
                rt_input_gain,
                rt_agc_max_gain,
                rt_noise_gate_peak,
            );
            g.realtime_audio_frames = if initial_audio.is_empty() { 0 } else { 1 };
            g.realtime_raw_peak = raw_peak;
            g.realtime_speech_detected = if initial_audio.is_empty() {
                false
            } else {
                g.realtime_speech_gate.push_frame(
                    initial_audio,
                    rt_input_gain,
                    rt_agc_max_gain,
                    rt_noise_gate_peak,
                ) || pcm16_rms_with_gain(initial_audio, effective_gain)
                    >= REALTIME_SPEECH_RMS_THRESHOLD
            };
            g.realtime_last_speech_at = if g.realtime_speech_detected {
                Some(Instant::now())
            } else {
                None
            };
            g.realtime_transcript_activity_at = None;
            g.realtime_user_transcript_done = false;
            g.realtime_user_transcript.clear();
            g.realtime_user_recorded = false;
            g.realtime_local_cmd_handled = false;
            g.realtime_turn_delegated = false;
            g.realtime_delegation_completed_at = None;
            g.realtime_proactive_allowed_until = None;
            g.realtime_filler_turn = false;
            g.pending_delegation_user = None;
            g.realtime_user_ts_ms = None;
            g.realtime_user_msg_id = None;
            g.current_turn_delegation_ms = None;
            g.assistant_full_text.clear();
            g.first_audio_seen = false;
            self.transition_locked(&mut g, FsmState::Listening, None);
        }
        self.arm_realtime_watchdog(false).await;
    }

    pub fn state(&self) -> FsmState {
        self.state_mirror.read().unwrap().state
    }

    pub fn turn_seq(&self) -> u64 {
        self.turn_seq_mirror.load(Ordering::SeqCst)
    }

    fn bump_turn_seq_locked(&self, g: &mut FsmInner) -> u64 {
        g.turn_seq += 1;
        self.turn_seq_mirror.store(g.turn_seq, Ordering::SeqCst);
        g.turn_seq
    }

    pub fn idle_since(&self) -> Instant {
        let m = self.state_mirror.read().unwrap();
        if m.state == FsmState::Listening && m.web_live_active {
            m.quiet_listening_since
        } else {
            m.idle_since
        }
    }

    /// True when the FSM is quiet enough for a background notification or narration:
    /// either `Idle`, or Web Live Voice sitting quietly in `Listening` with no user speech active.
    pub fn can_deliver_background_notification(&self) -> bool {
        let m = self.state_mirror.read().unwrap();
        m.state == FsmState::Idle
            || (m.state == FsmState::Listening && m.web_live_active && !m.web_live_speech_active)
    }

    fn can_deliver_background_notification_locked(g: &FsmInner) -> bool {
        if g.state == FsmState::Idle {
            return true;
        }
        g.state == FsmState::Listening
            && g.web_live_tx.is_some()
            && !g.utterance_finalized
            && !g.local_vad_speech_active
            && !g.realtime_speech_detected
            && !g.realtime_response_started
            && g.realtime_user_transcript.trim().is_empty()
    }

    fn mark_web_live_speech_active(&self, active: bool) {
        self.state_mirror.write().unwrap().web_live_speech_active = active;
    }

    pub async fn voice_thread_id(&self) -> Option<String> {
        self.inner.lock().await.voice_thread_id.clone()
    }

    pub async fn voice_thread_record(&self) -> Option<VoiceThreadRecord> {
        self.inner.lock().await.voice_thread_meta.clone()
    }

    pub async fn active_turn_id(&self) -> Option<String> {
        self.inner.lock().await.active_turn_id.clone()
    }

    fn voice_thread_policy(&self) -> VoiceThreadPolicy {
        VoiceThreadPolicy::from_opencode_config(self.opencode.config())
    }

    fn cancel_idle_coordinator_locked(g: &mut FsmInner) {
        g.idle_coordinator_gen = g.idle_coordinator_gen.wrapping_add(1);
        abort_join_handle_if_not_current(g.idle_coordinator_task.take());
    }

    fn cancel_voice_thread_maintenance_locked(g: &mut FsmInner) {
        Self::cancel_idle_coordinator_locked(g);
    }

    fn clear_stale_compacting_locked(g: &mut FsmInner) {
        if g.voice_thread_compacting
            && g.voice_thread_compact_started_at
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(VOICE_THREAD_COMPACT_TIMEOUT_SEC))
        {
            warn!(
                "Voice thread compaction timed out after {}s; clearing compacting flag",
                VOICE_THREAD_COMPACT_TIMEOUT_SEC
            );
            g.voice_thread_compacting = false;
            g.voice_thread_compact_turn_pending = false;
            g.voice_thread_compact_started_at = None;
        }
    }

    async fn persist_voice_thread_record(&self, record: &VoiceThreadRecord) {
        // When ConversationDb is configured, SQLite is the single source of truth;
        // keep legacy voice_thread.json writes only for DB-less unit tests.
        if self.db().is_some() {
            return;
        }
        let memory_cfg = self.memory_config.lock().await.clone();
        if let Some(cfg) = memory_cfg.as_ref() {
            if let Err(err) = save_voice_thread_record(&cfg.voice_thread_file, record) {
                warn!(
                    "Failed to persist voice thread record {}: {err}",
                    record.thread_id
                );
            }
        }
    }

    fn spawn_delete_opencode_session(&self, session_id: String) {
        if session_id.trim().is_empty() || !self.opencode.is_connected() {
            return;
        }
        let oc = Arc::clone(&self.opencode);
        tokio::spawn(async move {
            if let Err(err) = oc.delete_session(&session_id).await {
                debug!(
                    session_id = %session_id,
                    "Failed to delete rotated OpenCode session: {err}"
                );
            }
        });
    }

    async fn rotate_dialogue_thread_inner(
        &self,
        close_reason: &str,
        clear_handoff: bool,
        trigger_consolidation: bool,
    ) -> anyhow::Result<Option<ThreadRow>> {
        let (old_in_mem_sid, detached_rt) = {
            let mut g = self.inner.lock().await;
            Self::cancel_idle_coordinator_locked(&mut g);
            let old_sid = g.voice_thread_id.take();
            g.voice_thread_meta = None;
            g.voice_thread_settings = None;
            g.voice_thread_compacting = false;
            g.voice_thread_compact_turn_pending = false;
            g.voice_thread_compact_started_at = None;
            g.active_opencode_turn_epoch = None;
            g.active_opencode_seen_ids.clear();
            g.pending_delegation_user = None;
            g.realtime_user_ts_ms = None;
            g.realtime_user_msg_id = None;
            let has_rt = Self::has_active_realtime_locked(&g)
                || g.realtime_session.is_some()
                || g.realtime_event_task.is_some();
            let detached = if has_rt {
                Some(Self::detach_realtime_locked(&mut g, true, true))
            } else {
                None
            };
            (old_sid, detached)
        };

        if let Some(detached) = detached_rt {
            self.finish_detached_realtime_shutdown_core(detached, None, false)
                .await;
        }

        let mut old_sid_to_delete = old_in_mem_sid;
        let created_row = if let Some(db) = self.db() {
            let _db_guard = self.db_thread_lock.lock().await;
            let now_ms = chrono::Utc::now().timestamp_millis();
            let old_thread_opt = db.get_active_thread().await?;
            let handoff_json = if let Some(ref old_thread) = old_thread_opt {
                if old_sid_to_delete.is_none() {
                    old_sid_to_delete = old_thread.opencode_session_id.clone();
                }
                let hj = if clear_handoff {
                    None
                } else {
                    let recent_pairs = db
                        .get_last_turn_pairs(&old_thread.id, 2)
                        .await
                        .unwrap_or_default();
                    PreviousSessionHandoff::build(old_thread, close_reason, recent_pairs, now_ms)
                        .and_then(|h| serde_json::to_string(&h).ok())
                };
                db.close_thread(&old_thread.id, close_reason, hj.as_deref(), now_ms)
                    .await?;
                hj
            } else {
                None
            };

            let mut new_thread = NewThread::new(now_ms);
            new_thread.handoff_json = if clear_handoff { None } else { handoff_json };
            let fresh = db.create_thread(new_thread).await?;
            self.state_store
                .add_thread_divider(Some(&fresh.id), Some(fresh.created_at_ms));
            self.inner.lock().await.active_thread = Some(fresh.clone());
            Some(fresh)
        } else {
            if let Some(cfg) = self.memory_config.lock().await.as_ref() {
                if let Err(err) = clear_voice_thread_id(&cfg.voice_thread_file) {
                    warn!("Failed to clear persisted voice thread ID: {err}");
                }
            }
            self.state_store.add_thread_divider(None, None);
            None
        };

        if let Some(old_sid) = old_sid_to_delete {
            self.spawn_delete_opencode_session(old_sid);
        }

        let tm_opt = self.task_manager.read().unwrap().clone();
        if let Some(mgr) = tm_opt {
            mgr.reset_primary_worker().await;
        }

        if trigger_consolidation {
            let consolidator_opt = self.memory_consolidator.read().unwrap().clone();
            if let Some(consolidator) = consolidator_opt {
                tokio::spawn(async move {
                    if let Err(err) = consolidator.flush_now().await {
                        warn!("Post-rotation memory consolidation failed: {err}");
                    }
                });
            }
        }

        if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade) {
            this.spawn_warmup_voice_thread();
            if self.state() == FsmState::Idle {
                this.schedule_idle_coordinator().await;
            }
        }

        Ok(created_row)
    }

    /// Manually resets the active dialogue thread: closes the current SQLite thread, tears down
    /// Realtime WS, deletes the old OpenCode session asynchronously, kicks off async memory
    /// consolidation for the closed thread, and creates a fresh active thread (omitting
    /// `PreviousSessionHandoff` when `clear_handoff == true`).
    pub async fn reset_dialogue_thread(
        &self,
        reason: &str,
        clear_handoff: bool,
    ) -> anyhow::Result<ThreadRow> {
        let Some(_) = self.db() else {
            anyhow::bail!("conversation_db_not_configured");
        };
        let (need_abort, pending_approval_id) = {
            let mut g = self.inner.lock().await;
            let need = matches!(
                g.state,
                FsmState::Listening
                    | FsmState::Thinking
                    | FsmState::Speaking
                    | FsmState::FollowUp
                    | FsmState::AwaitingApproval
            );
            let aid = g.active_approval_id.take();
            if need {
                g.audio_buffer.clear();
                g.utterance_finalized = true;
            }
            (need, aid)
        };
        if let Some(aid) = pending_approval_id {
            self.state_store
                .resolve_approval(&aid, false, "dialogue_reset", true);
        }
        if need_abort {
            self.abort_active_response(true, true).await;
            self.return_to_idle().await;
        }
        let created = self
            .rotate_dialogue_thread_inner(reason, clear_handoff, true)
            .await?
            .ok_or_else(|| anyhow::anyhow!("conversation_db_not_configured"))?;
        Ok(created)
    }

    /// Abort only the currently active `engram_voice` turn and TTS playback,
    /// returning the FSM cleanly to `IDLE` without rotating the `voice_main`
    /// thread or cancelling any `BackgroundTaskManager` workers.
    pub async fn interrupt_active_turn(&self) -> bool {
        let (had_active, pending_approval_id, voice_tid, rt_session_to_cancel) = {
            let mut g = self.inner.lock().await;
            let active = matches!(
                g.state,
                FsmState::Listening
                    | FsmState::Thinking
                    | FsmState::Speaking
                    | FsmState::FollowUp
                    | FsmState::AwaitingApproval
            ) || g.active_turn_id.is_some()
                || g.active_clip_id.is_some()
                || g.tts_worker_task.is_some()
                || g.voice_front_task.is_some()
                || g.announce_task.is_some()
                || g.turn_guard_task.is_some()
                || g.process_audio_task.is_some()
                || g.realtime_turn_active
                || g.realtime_response_started;
            let aid = g.active_approval_id.take();
            let vtid = g.voice_thread_id.clone();
            let rt_sess = if g.realtime_turn_active || g.realtime_response_started {
                g.realtime_session.clone()
            } else {
                None
            };
            if active {
                g.audio_buffer.clear();
                g.utterance_finalized = true;
                g.realtime_turn_active = false;
                g.realtime_response_started = false;
            }
            (active, aid, vtid, rt_sess)
        };

        if let Some(aid) = pending_approval_id {
            self.state_store
                .resolve_approval(&aid, false, "dialogue_interrupt", true);
        }
        let cancelled_user_inputs = voice_tid
            .as_deref()
            .map(|tid| self.state_store.cancel_pending_user_inputs_for_thread(tid))
            .unwrap_or(0);
        if cancelled_user_inputs > 0 {
            self.turn_guard_notify.notify_waiters();
        }
        if let Some(sess) = rt_session_to_cancel {
            let _ = sess.send_response_cancel();
        }

        if had_active {
            self.abort_active_response(true, true).await;
            self.return_to_idle().await;
            return true;
        }
        if cancelled_user_inputs > 0 || self.state_store.active_turn_snapshot().is_some() {
            self.state_store.clear_active_turn();
            return true;
        }
        false
    }

    pub async fn reset_voice_thread(&self) {
        let _ = self
            .rotate_dialogue_thread_inner("manual_reset", false, false)
            .await;
    }

    async fn current_voice_thread_settings(&self) -> VoiceThreadSettings {
        let playback = self.state_store.media_playback_settings();
        let pipeline_mode = self.voice_config.lock().await.pipeline_mode;
        let cfg = self.opencode.config();
        VoiceThreadSettings {
            playback_mode: playback.mode,
            browser_music_service: playback.browser_music_service,
            pipeline_mode,
            working_model: cfg.resolved_front_model(),
            interactive_effort: cfg.resolved_front_effort(),
            reasoning_summary: cfg.reasoning_summary.trim().to_string(),
        }
    }

    pub async fn ensure_voice_thread(&self) -> anyhow::Result<String> {
        let current_settings = self.current_voice_thread_settings().await;
        let policy = self.voice_thread_policy();
        let now_sec = chrono::Utc::now().timestamp();
        let db_opt = self.db();

        if let Some(ref db) = db_opt {
            if let Ok(Some(fresh_row)) = db.get_active_thread().await {
                let mut g = self.inner.lock().await;
                g.active_thread = Some(fresh_row.clone());
                if let Some(tid) = g.voice_thread_id.clone() {
                    Self::clear_stale_compacting_locked(&mut g);
                    let needs_rotate = matches!(
                        evaluate_voice_thread_action(&fresh_row, policy, now_sec),
                        VoiceThreadAction::Rotate(_)
                    );
                    if fresh_row.opencode_session_id.as_deref() == Some(tid.as_str())
                        && g.voice_thread_settings.as_ref() == Some(&current_settings)
                        && !g.voice_thread_compacting
                        && !needs_rotate
                    {
                        return Ok(tid);
                    }
                }
            }
        } else {
            let mut g = self.inner.lock().await;
            Self::cancel_idle_coordinator_locked(&mut g);
            Self::clear_stale_compacting_locked(&mut g);
            if let Some(tid) = g.voice_thread_id.clone() {
                let needs_rotate = g.voice_thread_meta.as_ref().is_some_and(|m| {
                    matches!(
                        evaluate_voice_thread_action(m, policy, now_sec),
                        VoiceThreadAction::Rotate(_)
                    )
                });
                if g.voice_thread_settings.as_ref() == Some(&current_settings)
                    && !g.voice_thread_compacting
                    && !needs_rotate
                {
                    return Ok(tid);
                }
            }
        }

        let _guard = self.thread_init_lock.lock().await;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let now_sec = now_ms / 1000;

        let fresh_db_row = if let Some(ref db) = db_opt {
            db.get_active_thread().await.ok().flatten()
        } else {
            None
        };

        let (had_in_memory_thread, rotated_old_sid, rotated_reason, detached_rt) = {
            let mut g = self.inner.lock().await;
            Self::cancel_idle_coordinator_locked(&mut g);
            Self::clear_stale_compacting_locked(&mut g);
            if let Some(ref row) = fresh_db_row {
                g.active_thread = Some(row.clone());
            }

            let rotate_reason = if let Some(ref row) = fresh_db_row {
                match evaluate_voice_thread_action(row, policy, now_sec) {
                    VoiceThreadAction::Rotate(reason) => Some(reason),
                    _ => None,
                }
            } else {
                g.voice_thread_meta.as_ref().and_then(|m| {
                    match evaluate_voice_thread_action(m, policy, now_sec) {
                        VoiceThreadAction::Rotate(reason) => Some(reason),
                        _ => None,
                    }
                })
            };

            if let Some(tid) = g.voice_thread_id.clone() {
                let db_sid_matches = fresh_db_row
                    .as_ref()
                    .is_none_or(|r| r.opencode_session_id.as_deref() == Some(tid.as_str()));
                if db_sid_matches
                    && g.voice_thread_settings.as_ref() == Some(&current_settings)
                    && !g.voice_thread_compacting
                    && rotate_reason.is_none()
                {
                    return Ok(tid);
                }
                let reason_str = if let Some(reason) = rotate_reason {
                    info!("Rotating in-memory OpenCode voice session {tid} ({reason})");
                    Some(reason.close_reason())
                } else if g.voice_thread_compacting {
                    info!("Rotating OpenCode voice session {tid} (voice wake arrived while compaction was in flight)");
                    Some("compaction_interrupted".to_string())
                } else {
                    None
                };
                g.voice_thread_id = None;
                g.voice_thread_meta = None;
                g.voice_thread_settings = None;
                g.voice_thread_compacting = false;
                g.voice_thread_compact_turn_pending = false;
                g.voice_thread_compact_started_at = None;
                let has_rt = Self::has_active_realtime_locked(&g)
                    || g.realtime_session.is_some()
                    || g.realtime_event_task.is_some();
                let detached = if has_rt {
                    Some(Self::detach_realtime_locked(&mut g, true, true))
                } else {
                    None
                };
                (true, Some(tid), reason_str, detached)
            } else if let Some(reason) = rotate_reason {
                let old_sid = fresh_db_row
                    .as_ref()
                    .and_then(|r| r.opencode_session_id.clone());
                (false, old_sid, Some(reason.close_reason()), None)
            } else {
                (false, None, None, None)
            }
        };

        // Bug T3: tear down any stale Realtime WS session pointing at the rotated voice_main session.
        if let Some(detached) = detached_rt {
            info!("Tearing down stale Realtime WS session after voice_main rotation");
            self.finish_detached_realtime_shutdown_core(detached, None, false)
                .await;
        }
        // Bug T4: delete the superseded OpenCode session asynchronously.
        if let Some(old_sid) = rotated_old_sid {
            self.spawn_delete_opencode_session(old_sid);
        }

        // If SQLite is active and rotation triggered, close the old thread with a zero-LLM handoff
        // and open a fresh active thread row.
        let mut active_db_thread = if let Some(ref db) = db_opt {
            if let Some(ref reason_str) = rotated_reason {
                let _db_guard = self.db_thread_lock.lock().await;
                let handoff_json = if let Some(ref old_row) = fresh_db_row {
                    let recent_pairs = db
                        .get_last_turn_pairs(&old_row.id, 2)
                        .await
                        .unwrap_or_default();
                    let hj = PreviousSessionHandoff::build(old_row, reason_str, recent_pairs, now_ms)
                        .and_then(|h| serde_json::to_string(&h).ok());
                    if let Err(err) = db
                        .close_thread(&old_row.id, reason_str, hj.as_deref(), now_ms)
                        .await
                    {
                        warn!("Failed to close rotated thread {}: {err}", old_row.id);
                    }
                    hj
                } else {
                    None
                };
                let mut new_thr = NewThread::new(now_ms);
                new_thr.handoff_json = handoff_json;
                match db.create_thread(new_thr).await {
                    Ok(created) => {
                        self.state_store
                            .add_thread_divider(Some(&created.id), Some(created.created_at_ms));
                        self.inner.lock().await.active_thread = Some(created.clone());
                        let consolidator_opt = self.memory_consolidator.read().unwrap().clone();
                        if let Some(c) = consolidator_opt {
                            tokio::spawn(async move {
                                if let Err(err) = c.flush_idle().await {
                                    warn!("Post-rotation memory consolidation failed: {err}");
                                }
                            });
                        }
                        Some(created)
                    }
                    Err(err) => {
                        warn!("Failed to create fresh rotated SQLite thread: {err}");
                        None
                    }
                }
            } else {
                self.ensure_active_db_thread().await
            }
        } else {
            if rotated_reason.is_some() {
                self.state_store.add_thread_divider(None, None);
            }
            None
        };

        let memory_cfg = self.memory_config.lock().await.clone();
        let profile_opt = memory_cfg
            .as_ref()
            .and_then(|cfg| load_profile_instructions(&cfg.obsidian_vault_path));
        let skills_dir = self.skills_dir.read().unwrap().clone();
        let base_instructions = build_voice_instructions_for_mode(
            MediaPlaybackSettings {
                mode: current_settings.playback_mode,
                browser_music_service: current_settings.browser_music_service,
                ..MediaPlaybackSettings::default()
            },
            profile_opt.as_deref(),
            &skills_dir,
            current_settings.pipeline_mode,
        );

        for attempt in 0..2 {
            let mut instructions = base_instructions.clone();
            if let Some(handoff_block) = active_db_thread.as_ref().and_then(handoff_block_from_thread) {
                instructions.push_str("\n\n");
                instructions.push_str(&handoff_block);
            }

            if let Some(ref db) = db_opt {
                if attempt == 0 && !had_in_memory_thread && rotated_reason.is_none() {
                    if let Some(ref row) = active_db_thread {
                        if let Some(saved_id) = row
                            .opencode_session_id
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            let resume_started = Instant::now();
                            match self
                                .opencode
                                .resume_session_with_agent(saved_id, &instructions, Some(AGENT_VOICE))
                                .await
                            {
                                Ok(resumed_id) => {
                                    let resume_ms = resume_started.elapsed().as_millis() as u64;
                                    let _db_guard = self.db_thread_lock.lock().await;
                                    let latest_active = db.get_active_thread().await.ok().flatten();
                                    if latest_active.as_ref().map(|r| r.id.as_str())
                                        != Some(row.id.as_str())
                                    {
                                        warn!(
                                            stale_thread_id = %row.id,
                                            new_thread_id = ?latest_active.as_ref().map(|r| r.id.as_str()),
                                            "Active thread rotated during OpenCode resume_session; retrying on fresh thread"
                                        );
                                        if resumed_id != saved_id {
                                            self.spawn_delete_opencode_session(resumed_id);
                                        }
                                        let mut g = self.inner.lock().await;
                                        g.active_thread = latest_active.clone();
                                        if let Some(existing) = g.voice_thread_id.clone() {
                                            if latest_active.as_ref().is_some_and(|r| {
                                                r.opencode_session_id.as_deref()
                                                    == Some(existing.as_str())
                                            }) {
                                                return Ok(existing);
                                            }
                                        }
                                        drop(g);
                                        active_db_thread = latest_active;
                                        continue;
                                    }
                                    info!(
                                        thread_id = %resumed_id,
                                        db_thread_id = %row.id,
                                        resume_ms,
                                        "Resumed persisted OpenCode voice session from SQLite"
                                    );
                                    if resumed_id != saved_id {
                                        let _ = db
                                            .update_thread_opencode_session(&row.id, Some(&resumed_id))
                                            .await;
                                    }
                                    let mut updated_row = latest_active.unwrap_or_else(|| row.clone());
                                    updated_row.opencode_session_id = Some(resumed_id.clone());
                                    let rec = thread_row_to_voice_record(&updated_row)
                                        .unwrap_or_else(|| VoiceThreadRecord::new(&resumed_id, now_sec));
                                    let mut g = self.inner.lock().await;
                                    g.active_thread = Some(updated_row);
                                    g.voice_thread_id = Some(resumed_id.clone());
                                    g.voice_thread_meta = Some(rec);
                                    g.voice_thread_settings = Some(current_settings);
                                    g.voice_thread_compacting = false;
                                    g.voice_thread_compact_turn_pending = false;
                                    g.voice_thread_compact_started_at = None;
                                    return Ok(resumed_id);
                                }
                                Err(err) => {
                                    warn!(
                                        "Failed to resume SQLite-persisted voice session {saved_id}; starting a new session: {err}"
                                    );
                                }
                            }
                        }
                    }
                }
            } else if attempt == 0 && !had_in_memory_thread {
                if let Some(cfg) = memory_cfg.as_ref() {
                    if let Some(mut saved_rec) = load_voice_thread_record(&cfg.voice_thread_file) {
                        if let VoiceThreadAction::Rotate(reason) =
                            evaluate_voice_thread_action(&saved_rec, policy, now_sec)
                        {
                            info!(
                                "Persisted OpenCode voice session {} requires rotation ({reason}); starting a fresh session",
                                saved_rec.thread_id
                            );
                            self.spawn_delete_opencode_session(saved_rec.thread_id.clone());
                            if let Err(err) = clear_voice_thread_id(&cfg.voice_thread_file) {
                                warn!("Failed to clear expired persisted voice thread ID: {err}");
                            }
                        } else {
                            let saved_id = saved_rec.thread_id.clone();
                            let resume_started = Instant::now();
                            match self
                                .opencode
                                .resume_session_with_agent(
                                    &saved_id,
                                    &instructions,
                                    Some(AGENT_VOICE),
                                )
                                .await
                            {
                                Ok(resumed_id) => {
                                    let resume_ms = resume_started.elapsed().as_millis() as u64;
                                    info!(
                                        thread_id = %resumed_id,
                                        resume_ms,
                                        "Resumed persisted OpenCode voice session"
                                    );
                                    saved_rec.thread_id = resumed_id.clone();
                                    if saved_rec.created_at_epoch_sec.is_none() {
                                        saved_rec.created_at_epoch_sec = Some(now_sec);
                                    }
                                    if let Err(err) =
                                        save_voice_thread_record(&cfg.voice_thread_file, &saved_rec)
                                    {
                                        warn!("Failed to update persisted voice thread record: {err}");
                                    }
                                    let mut g = self.inner.lock().await;
                                    g.voice_thread_id = Some(resumed_id.clone());
                                    g.voice_thread_meta = Some(saved_rec);
                                    g.voice_thread_settings = Some(current_settings);
                                    g.voice_thread_compacting = false;
                                    g.voice_thread_compact_turn_pending = false;
                                    g.voice_thread_compact_started_at = None;
                                    return Ok(resumed_id);
                                }
                                Err(err) => {
                                    warn!(
                                        "Failed to resume persisted voice session {saved_id}; starting a new session: {err}"
                                    );
                                }
                            }
                        }
                    }
                }
            }

            let tid = self
                .opencode
                .create_session_with_agent(
                    &instructions,
                    None,
                    Some("voice_main"),
                    Some(AGENT_VOICE),
                )
                .await?;

            if let (Some(ref db), Some(ref row)) = (&db_opt, &active_db_thread) {
                // Guard against concurrent rotate_dialogue_thread_inner closing `row` while
                // `create_session` was awaiting network I/O.
                let _db_guard = self.db_thread_lock.lock().await;
                let latest_active = db.get_active_thread().await.ok().flatten();
                if latest_active.as_ref().map(|r| r.id.as_str()) != Some(row.id.as_str()) {
                    warn!(
                        stale_thread_id = %row.id,
                        new_thread_id = ?latest_active.as_ref().map(|r| r.id.as_str()),
                        orphaned_session = %tid,
                        "Active thread rotated during OpenCode create_session; discarding orphaned session"
                    );
                    self.spawn_delete_opencode_session(tid);
                    let mut g = self.inner.lock().await;
                    g.active_thread = latest_active.clone();
                    if let Some(existing) = g.voice_thread_id.clone() {
                        if latest_active.as_ref().is_some_and(|r| {
                            r.opencode_session_id.as_deref() == Some(existing.as_str())
                        }) {
                            return Ok(existing);
                        }
                    }
                    drop(g);
                    active_db_thread = latest_active;
                    continue;
                }
                if let Err(err) = db.update_thread_opencode_session(&row.id, Some(&tid)).await {
                    warn!("Failed to persist opencode_session_id {tid} on thread {}: {err}", row.id);
                }
                let mut updated_row = latest_active.unwrap_or_else(|| row.clone());
                updated_row.opencode_session_id = Some(tid.clone());
                let new_rec = thread_row_to_voice_record(&updated_row)
                    .unwrap_or_else(|| VoiceThreadRecord::new(&tid, now_sec));

                let mut g = self.inner.lock().await;
                if let Some(existing) = g.voice_thread_id.clone() {
                    if g.voice_thread_settings.as_ref() == Some(&current_settings)
                        && !g.voice_thread_compacting
                        && updated_row.opencode_session_id.as_deref() == Some(existing.as_str())
                    {
                        return Ok(existing);
                    }
                }
                g.active_thread = Some(updated_row);
                g.voice_thread_id = Some(tid.clone());
                g.voice_thread_meta = Some(new_rec);
                g.voice_thread_settings = Some(current_settings);
                g.voice_thread_compacting = false;
                g.voice_thread_compact_turn_pending = false;
                g.voice_thread_compact_started_at = None;
                return Ok(tid);
            }

            let new_rec = VoiceThreadRecord::new(&tid, chrono::Utc::now().timestamp());
            if let Some(cfg) = memory_cfg.as_ref() {
                if let Err(err) = save_voice_thread_record(&cfg.voice_thread_file, &new_rec) {
                    warn!("Failed to persist voice thread record {tid}: {err}");
                }
            }

            let mut g = self.inner.lock().await;
            if let Some(existing) = g.voice_thread_id.clone() {
                if g.voice_thread_settings.as_ref() == Some(&current_settings)
                    && !g.voice_thread_compacting
                {
                    return Ok(existing);
                }
            }
            g.voice_thread_id = Some(tid.clone());
            g.voice_thread_meta = Some(new_rec);
            g.voice_thread_settings = Some(current_settings);
            g.voice_thread_compacting = false;
            g.voice_thread_compact_turn_pending = false;
            g.voice_thread_compact_started_at = None;
            return Ok(tid);
        }

        anyhow::bail!("active_thread_rotated_mid_flight")
    }

    fn can_run_voice_thread_maintenance_locked(g: &FsmInner, now: Instant) -> bool {
        g.state == FsmState::Idle
            && !g.realtime_connecting
            && !g.realtime_turn_active
            && !g.realtime_delegation_in_flight
            && g.active_turn_id.is_none()
            && !g.voice_thread_compacting
            && g.realtime_proactive_allowed_until.is_none_or(|t| now >= t)
    }

    /// Unified `FsmState::Idle` Lifecycle Coordinator: wakes strictly at the earliest due
    /// deadline (no busy-polling) to coordinate memory consolidation, automatic thread rotation,
    /// mid-session compaction, idle Realtime WS teardown, and daily SQLite retention sweeps.
    pub async fn schedule_idle_coordinator(self: &Arc<Self>) {
        let my_gen = {
            let mut g = self.inner.lock().await;
            Self::clear_stale_compacting_locked(&mut g);
            if g.state != FsmState::Idle {
                return;
            }
            g.idle_coordinator_gen = g.idle_coordinator_gen.wrapping_add(1);
            g.idle_coordinator_gen
        };
        let this = Arc::clone(self);
        let handle = tokio::spawn(this.run_idle_coordinator_loop(my_gen));
        let prev = {
            let mut g = self.inner.lock().await;
            if g.idle_coordinator_gen == my_gen && g.state == FsmState::Idle {
                g.idle_coordinator_task.replace(handle)
            } else {
                handle.abort();
                None
            }
        };
        abort_join_handle_if_not_current(prev);
    }

    pub async fn schedule_voice_thread_maintenance(self: &Arc<Self>) {
        self.schedule_idle_coordinator().await;
    }

    fn run_idle_coordinator_loop(
        self: Arc<Self>,
        coordinator_gen: u64,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
        let mut consolidation_dispatched = false;
        loop {
            let now = Instant::now();
            let now_ms = chrono::Utc::now().timestamp_millis();
            let now_sec = now_ms / 1000;

            let (
                veto_sleep,
                has_rt,
                rt_idle_anchor,
                idle_since,
                _in_mem_sid,
                in_mem_meta,
            ) = {
                let mut g = self.inner.lock().await;
                Self::clear_stale_compacting_locked(&mut g);
                if g.state != FsmState::Idle || g.idle_coordinator_gen != coordinator_gen {
                    return;
                }
                if g.realtime_delegation_in_flight
                    && g.realtime_delegation_started_at
                        .is_some_and(|t| t.elapsed() >= Duration::from_secs(180))
                {
                    g.realtime_delegation_in_flight = false;
                    g.realtime_active_delegation_ids.clear();
                    g.realtime_delegation_started_at = None;
                }
                if g.realtime_delegation_in_flight {
                    let rem = g
                        .realtime_delegation_started_at
                        .map(|t| Duration::from_secs(180).saturating_sub(t.elapsed()))
                        .unwrap_or(Duration::from_secs(5))
                        .max(Duration::from_millis(50));
                    (
                        Some(rem),
                        false,
                        g.realtime_idle_anchor,
                        g.idle_since,
                        None,
                        None,
                    )
                } else if let Some(until) = g.realtime_proactive_allowed_until {
                    if now < until {
                        (
                            Some(until.saturating_duration_since(now).max(Duration::from_millis(20))),
                            false,
                            g.realtime_idle_anchor,
                            g.idle_since,
                            None,
                            None,
                        )
                    } else {
                        g.realtime_proactive_allowed_until = None;
                        (
                            None,
                            Self::has_active_realtime_locked(&g),
                            g.realtime_idle_anchor,
                            g.idle_since,
                            g.voice_thread_id.clone(),
                            g.voice_thread_meta.clone(),
                        )
                    }
                } else if g.realtime_connecting
                    || g.realtime_turn_active
                    || g.active_turn_id.is_some()
                    || g.voice_thread_compacting
                {
                    return;
                } else {
                    (
                        None,
                        Self::has_active_realtime_locked(&g),
                        g.realtime_idle_anchor,
                        g.idle_since,
                        g.voice_thread_id.clone(),
                        g.voice_thread_meta.clone(),
                    )
                }
            };

            if let Some(wait) = veto_sleep {
                tokio::time::sleep(wait).await;
                continue;
            }

            if self.state_store.has_pending_approval_or_user_input() {
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }

            let policy = self.voice_thread_policy();
            let maint_idle_sec = self
                .opencode
                .config()
                .voice_thread_maintenance_idle_sec
                .clamp(0.0, 600.0);
            let rt_timeout_sec = self
                .voice_config
                .lock()
                .await
                .realtime_idle_timeout_sec
                .clamp(0.01, 1800.0);
            let mem_cfg = self.memory_config.lock().await.clone();
            let consolidate_idle_sec = mem_cfg
                .as_ref()
                .map(|c| c.consolidate_idle_sec.clamp(0.0, 3600.0))
                .unwrap_or(60.0);
            let retention_days = mem_cfg
                .as_ref()
                .map(|c| c.history_retention_days)
                .unwrap_or(365);

            let db_opt = self.db();
            let active_thread = if let Some(ref db) = db_opt {
                db.get_active_thread().await.ok().flatten()
            } else {
                None
            };
            if let Some(ref row) = active_thread {
                self.inner.lock().await.active_thread = Some(row.clone());
            }

            let mut next_deadline: Option<Duration> = None;
            let mut push_deadline = |d: Duration| {
                next_deadline = Some(match next_deadline {
                    Some(prev) => prev.min(d),
                    None => d,
                });
            };

            // Check 1: SQLite-driven Memory Consolidation (runs asynchronously in its own temp session).
            let consolidator_opt = self.memory_consolidator.read().unwrap().clone();
            if let (Some(ref db), Some(consolidator)) = (&db_opt, consolidator_opt) {
                let pending_count = db
                    .count_pending_memory_messages(MAX_CONSOLIDATION_ATTEMPTS)
                    .await
                    .unwrap_or(0);
                if pending_count > 0 && !consolidation_dispatched && !consolidator.is_running() {
                    let user_idle_sec = active_thread
                        .as_ref()
                        .and_then(|t| t.last_user_turn_at_ms)
                        .map(|ts| (now_ms.saturating_sub(ts).max(0) as f64) / 1000.0)
                        .unwrap_or_else(|| idle_since.elapsed().as_secs_f64());
                    let backoff = consolidator.next_backoff_delay().await;
                    if user_idle_sec >= consolidate_idle_sec && backoff.is_none() {
                        consolidation_dispatched = true;
                        let this = Arc::clone(&self);
                        tokio::spawn(async move {
                            if let Err(err) = consolidator.flush_idle().await {
                                warn!("Idle memory consolidation failed: {err}");
                            }
                            if this.state() == FsmState::Idle {
                                this.schedule_idle_coordinator().await;
                            }
                        });
                    } else {
                        let idle_rem = Duration::from_secs_f64(
                            (consolidate_idle_sec - user_idle_sec).max(0.0),
                        );
                        let due = match backoff {
                            Some(b) => idle_rem.max(b),
                            None => idle_rem,
                        };
                        push_deadline(due.max(Duration::from_millis(20)));
                    }
                } else if pending_count > 0 && !consolidation_dispatched && consolidator.is_running()
                {
                    // Another consolidation pass (e.g. post-rotation flush_now) is in progress;
                    // re-check shortly so any remaining delta or backoff retry is picked up.
                    push_deadline(Duration::from_secs(5));
                }
            }

            // Check 2 & Check 3: Thread Rotation & Mid-Session Compaction.
            let lifecycle_state: Option<VoiceThreadLifecycleState> =
                if let Some(ref row) = active_thread {
                    Some(VoiceThreadLifecycleState::from(row))
                } else {
                    in_mem_meta.as_ref().map(VoiceThreadLifecycleState::from)
                };
            let opencode_ready =
                self.opencode.is_connected() && self.opencode.is_authenticated();

            if let Some(ref state_snap) = lifecycle_state {
                // Skip legacy OpenCode voice_main compaction while VoiceFrontClient handles dialogue turns.
                let action = match evaluate_voice_thread_action(state_snap, policy, now_sec) {
                    VoiceThreadAction::Compact(_) if self.is_voice_front_enabled() => {
                        VoiceThreadAction::None
                    }
                    other => other,
                };
                match action {
                    VoiceThreadAction::Rotate(
                        crate::dialogue::thread_lifecycle::VoiceThreadMaintenanceReason::IdleAccumulated { .. }
                        | crate::dialogue::thread_lifecycle::VoiceThreadMaintenanceReason::StaleIdle { .. },
                    ) => {
                        // Soft idle / stale idle rotation is already anchored to last_user_turn_at_ms.
                        let executed = self.run_voice_thread_maintenance_now().await;
                        if !matches!(executed, VoiceThreadAction::None) {
                            continue;
                        }
                    }
                    VoiceThreadAction::Rotate(_) | VoiceThreadAction::Compact(_) => {
                        if opencode_ready || db_opt.is_some() {
                            let idle_elapsed = idle_since.elapsed().as_secs_f64();
                            if idle_elapsed >= maint_idle_sec {
                                let executed = self.run_voice_thread_maintenance_now().await;
                                if !matches!(executed, VoiceThreadAction::None) {
                                    continue;
                                }
                            } else {
                                push_deadline(Duration::from_secs_f64(
                                    (maint_idle_sec - idle_elapsed).max(0.01),
                                ));
                            }
                        }
                    }
                    VoiceThreadAction::None => {
                        // Compute exact future wall-clock deadlines for idle/age rotation rules.
                        if let Some(last_sec) = state_snap.last_user_turn_at_epoch_sec {
                            let eff_tokens = state_snap.effective_tokens();
                            let soft_accumulated = (policy.rotate_soft_turns > 0
                                && state_snap.dialogue_turns >= policy.rotate_soft_turns)
                                || (policy.rotate_soft_tokens > 0
                                    && eff_tokens >= policy.rotate_soft_tokens);
                            if policy.rotate_idle_sec > 0 && soft_accumulated {
                                let due_sec = last_sec
                                    .saturating_add(policy.rotate_idle_sec as i64)
                                    .saturating_sub(now_sec)
                                    .max(1) as u64;
                                push_deadline(Duration::from_secs(due_sec));
                            }
                            if policy.stale_idle_hours > 0 && state_snap.dialogue_turns >= 1 {
                                let due_sec = last_sec
                                    .saturating_add((policy.stale_idle_hours as i64).saturating_mul(3600))
                                    .saturating_sub(now_sec)
                                    .max(1) as u64;
                                push_deadline(Duration::from_secs(due_sec));
                            }
                        }
                        if policy.rotate_max_age_hours > 0 && state_snap.has_activity() {
                            if let Some(created_sec) = state_snap.created_at_epoch_sec {
                                let due_sec = created_sec
                                    .saturating_add(
                                        (policy.rotate_max_age_hours as i64).saturating_mul(3600),
                                    )
                                    .saturating_sub(now_sec)
                                    .max(1) as u64;
                                push_deadline(Duration::from_secs(due_sec));
                            }
                        }
                    }
                }
            }

            // Check 4: Idle Realtime WS teardown when session stays open.
            if has_rt {
                let rt_elapsed = rt_idle_anchor.elapsed().as_secs_f64();
                if rt_elapsed >= rt_timeout_sec {
                    let detached = {
                        let mut g = self.inner.lock().await;
                        if g.state == FsmState::Idle
                            && Self::has_active_realtime_locked(&g)
                            && !g.realtime_delegation_in_flight
                            && g.realtime_proactive_allowed_until
                                .is_none_or(|until| Instant::now() >= until)
                        {
                            Some(Self::detach_realtime_locked(&mut g, true, false))
                        } else {
                            None
                        }
                    };
                    if let Some(detached) = detached {
                        info!("Realtime WS idle timeout ({rt_timeout_sec}s); closing session.");
                        self.finish_detached_realtime_shutdown_core(detached, None, true)
                            .await;
                        continue;
                    }
                } else {
                    push_deadline(Duration::from_secs_f64(
                        (rt_timeout_sec - rt_elapsed).max(0.005),
                    ));
                }
            }

            // Check 5: Daily SQLite retention sweep for closed threads.
            if let Some(ref db) = db_opt {
                if retention_days > 0 {
                    let daily = Duration::from_secs(86_400);
                    let due_retention = {
                        let last = self.last_retention_prune.lock().await;
                        match *last {
                            None => None,
                            Some(ts) => {
                                let el = ts.elapsed();
                                if el >= daily {
                                    None
                                } else {
                                    Some(daily.saturating_sub(el))
                                }
                            }
                        }
                    };
                    if let Some(rem) = due_retention {
                        push_deadline(rem);
                    } else {
                        *self.last_retention_prune.lock().await = Some(Instant::now());
                        match db.prune_expired_threads(retention_days, now_ms).await {
                            Ok(deleted) if deleted > 0 => {
                                info!(
                                    deleted,
                                    retention_days,
                                    "Pruned expired closed dialogue threads during Idle sweep"
                                );
                            }
                            Ok(_) => {}
                            Err(err) => {
                                warn!("Idle SQLite thread retention sweep failed: {err}");
                            }
                        }
                        push_deadline(daily);
                    }
                }
            }

            let Some(wait) = next_deadline else {
                return;
            };
            tokio::time::sleep(wait.max(Duration::from_millis(10))).await;
        }
        })
    }

    pub async fn run_voice_thread_maintenance_now(self: &Arc<Self>) -> VoiceThreadAction {
        let db_opt = self.db();
        let fresh_db_row = if let Some(ref db) = db_opt {
            db.get_active_thread().await.ok().flatten()
        } else {
            None
        };
        let policy = self.voice_thread_policy();
        let now_sec = chrono::Utc::now().timestamp();
        let (tid_opt, action, detached_rt) = {
            let mut g = self.inner.lock().await;
            Self::clear_stale_compacting_locked(&mut g);
            if !Self::can_run_voice_thread_maintenance_locked(&g, Instant::now())
                || self.state_store.has_pending_approval_or_user_input()
            {
                return VoiceThreadAction::None;
            }
            if let Some(ref row) = fresh_db_row {
                g.active_thread = Some(row.clone());
            }
            let action = if let Some(ref row) = fresh_db_row {
                evaluate_voice_thread_action(row, policy, now_sec)
            } else if let Some(meta) = g.voice_thread_meta.as_ref() {
                evaluate_voice_thread_action(meta, policy, now_sec)
            } else {
                return VoiceThreadAction::None;
            };
            if matches!(action, VoiceThreadAction::None) {
                return VoiceThreadAction::None;
            }
            let tid_opt = g
                .voice_thread_id
                .clone()
                .or_else(|| fresh_db_row.as_ref().and_then(|r| r.opencode_session_id.clone()));

            if matches!(action, VoiceThreadAction::Compact(_)) {
                if self.is_voice_front_enabled() {
                    debug!("Skipping idle OpenCode voice_main compaction while VoiceFront is active");
                    return VoiceThreadAction::None;
                }
                if tid_opt.is_none()
                    || !self.opencode.is_connected()
                    || !self.opencode.is_authenticated()
                {
                    return VoiceThreadAction::None;
                }
            } else if db_opt.is_none()
                && (!self.opencode.is_connected() || !self.opencode.is_authenticated())
            {
                return VoiceThreadAction::None;
            }

            let has_rt = Self::has_active_realtime_locked(&g)
                || g.realtime_session.is_some()
                || g.realtime_event_task.is_some();
            let detached = if has_rt {
                Some(Self::detach_realtime_locked(&mut g, true, true))
            } else {
                if matches!(action, VoiceThreadAction::Compact(_)) {
                    g.voice_thread_compacting = true;
                    g.voice_thread_compact_turn_pending = true;
                    g.voice_thread_compact_started_at = Some(Instant::now());
                }
                None
            };
            (tid_opt, action, detached)
        };

        if let Some(detached) = detached_rt {
            info!(
                thread_id = ?tid_opt,
                "Tearing down idle Realtime WS session before voice session maintenance"
            );
            self.finish_detached_realtime_shutdown_core(detached, None, false)
                .await;
            let still_eligible = {
                let mut g = self.inner.lock().await;
                Self::clear_stale_compacting_locked(&mut g);
                let ok = Self::can_run_voice_thread_maintenance_locked(&g, Instant::now())
                    && !Self::has_active_realtime_locked(&g)
                    && g.realtime_session.is_none()
                    && g.realtime_event_task.is_none()
                    && (tid_opt.is_none()
                        || g.voice_thread_id.as_deref() == tid_opt.as_deref()
                        || fresh_db_row.is_some());
                if ok && matches!(action, VoiceThreadAction::Compact(_)) {
                    g.voice_thread_compacting = true;
                    g.voice_thread_compact_turn_pending = true;
                    g.voice_thread_compact_started_at = Some(Instant::now());
                }
                ok
            };
            if !still_eligible {
                return VoiceThreadAction::None;
            }
        }

        match action {
            VoiceThreadAction::None => VoiceThreadAction::None,
            VoiceThreadAction::Rotate(reason) => {
                let reason_str = reason.close_reason();
                info!(
                    thread_id = ?tid_opt,
                    "Auto-rotating idle dialogue thread ({reason_str})"
                );
                if let Err(err) = self
                    .rotate_dialogue_thread_inner(&reason_str, false, true)
                    .await
                {
                    warn!("Auto-rotation failed: {err}");
                }
                action
            }
            VoiceThreadAction::Compact(reason) => {
                let Some(tid) = tid_opt else {
                    return VoiceThreadAction::None;
                };
                info!("Auto-compacting idle OpenCode voice session {tid} ({reason})");
                let compact_started = Instant::now();
                match self.opencode.compact_session(&tid).await {
                    Ok(_) => {
                        let compact_ms = compact_started.elapsed().as_millis() as u64;
                        info!(
                            thread_id = %tid,
                            compact_ms,
                            "Started idle OpenCode voice session compaction"
                        );
                        if self.opencode.is_mock_mode() {
                            self.record_voice_thread_compacted(&tid).await;
                        }
                        action
                    }
                    Err(err) => {
                        warn!(
                            "Auto-compaction failed for OpenCode voice session {tid} ({err}); rotating to a fresh session instead"
                        );
                        let reason_str = format!("compact_failed: {}", reason.close_reason());
                        let _ = self
                            .rotate_dialogue_thread_inner(&reason_str, false, true)
                            .await;
                        VoiceThreadAction::Rotate(reason)
                    }
                }
            }
        }
    }

    async fn record_voice_thread_compacted(&self, thread_id: &str) {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let now_sec = now_ms / 1000;
        let is_mock = self.opencode.is_mock_mode();
        let (rec_to_save, db_thread_id, was_compacting) = {
            let mut g = self.inner.lock().await;
            if g.voice_thread_id.as_deref() != Some(thread_id) {
                return;
            }
            let was_comp = g.voice_thread_compacting;
            g.voice_thread_compacting = false;
            if is_mock {
                g.voice_thread_compact_turn_pending = false;
            }
            let compact_ms = g
                .voice_thread_compact_started_at
                .take()
                .map(|t| t.elapsed().as_millis() as u64);
            let meta = g
                .voice_thread_meta
                .get_or_insert_with(|| VoiceThreadRecord::new(thread_id, now_sec));
            // Idempotent guard in case both `item/completed(contextCompaction)` and
            // `thread/compacted` arrive for the same compaction cycle.
            let recently_recorded = meta
                .last_compacted_at_epoch_sec
                .is_some_and(|prev| now_sec.saturating_sub(prev) <= 5)
                && meta.turns_since_compact == 0;
            if !recently_recorded {
                meta.compaction_count = meta.compaction_count.saturating_add(1);
                meta.turns_since_compact = 0;
                meta.last_input_tokens = 0;
                meta.last_compacted_at_epoch_sec = Some(now_sec);
                let rec = meta.clone();
                let db_tid = g.active_thread.as_mut().map(|row| {
                    row.compaction_count = row.compaction_count.saturating_add(1);
                    row.turns_since_compact = 0;
                    row.last_input_tokens = 0;
                    row.last_compacted_at_ms = Some(now_ms);
                    row.id.clone()
                });
                info!(
                    thread_id = %thread_id,
                    compact_ms = ?compact_ms,
                    compaction_count = rec.compaction_count,
                    total_turns = rec.turn_count,
                    "OpenCode voice session compacted"
                );
                (Some(rec), db_tid, was_comp)
            } else {
                (None, None, was_comp)
            }
        };
        if let (Some(db), Some(db_tid)) = (self.db(), db_thread_id) {
            if let Err(err) = db.record_thread_compaction(&db_tid, now_ms).await {
                warn!("Failed to record compaction in SQLite for {db_tid}: {err}");
            }
        }
        let saved_record = rec_to_save.is_some();
        if let Some(rec) = rec_to_save {
            self.persist_voice_thread_record(&rec).await;
            if self.state() == FsmState::Idle {
                if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade) {
                    this.spawn_warmup_voice_thread();
                }
            }
        }
        if (was_compacting || saved_record) && self.state() == FsmState::Idle {
            if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade) {
                this.schedule_idle_coordinator().await;
            }
        }
    }

    async fn on_opencode_token_usage(&self, thread_id: &str, usage: ThreadTokenUsage) {
        if usage.last_input_tokens == 0 {
            return;
        }
        let now_sec = chrono::Utc::now().timestamp();
        let (rec_to_save, db_thread_id) = {
            let mut g = self.inner.lock().await;
            if g.voice_thread_id.as_deref() != Some(thread_id) {
                return;
            }
            if g.voice_thread_compacting || g.voice_thread_compact_turn_pending {
                return;
            }
            let rec = {
                let meta = g
                    .voice_thread_meta
                    .get_or_insert_with(|| VoiceThreadRecord::new(thread_id, now_sec));
                meta.last_input_tokens = usage.last_input_tokens;
                meta.clone()
            };
            let db_tid = g.active_thread.as_mut().map(|row| {
                row.last_input_tokens = usage.last_input_tokens;
                row.id.clone()
            });
            (Some(rec), db_tid)
        };
        if let (Some(db), Some(db_tid)) = (self.db(), db_thread_id) {
            if let Err(err) = db
                .update_thread_input_tokens(&db_tid, usage.last_input_tokens)
                .await
            {
                warn!("Failed to update SQLite input tokens for {db_tid}: {err}");
            }
        }
        if let Some(rec) = rec_to_save {
            self.persist_voice_thread_record(&rec).await;
        }
    }

    async fn on_opencode_session_compacted(&self, thread_id: &str) {
        self.record_voice_thread_compacted(thread_id).await;
    }

    pub fn spawn_warmup_voice_thread(self: &Arc<Self>) {
        if self.opencode.is_mock_mode()
            || !self.opencode.is_connected()
            || !self.opencode.is_authenticated()
        {
            return;
        }
        let this = Arc::clone(self);
        tokio::spawn(async move {
            match this.ensure_voice_thread().await {
                Ok(tid) => {
                    info!("Pre-warmed OpenCode voice session {tid}");
                    let voice_cfg = this.voice_config.lock().await.clone();
                    if voice_cfg.pipeline_mode == VoicePipelineMode::Realtime {
                        let should_prewarm_rt = {
                            let mut g = this.inner.lock().await;
                            let idle_and_cold = g.state == FsmState::Idle
                                && !Self::has_active_realtime_locked(&g)
                                && !g.realtime_connecting
                                && !g
                                    .realtime_connect_task
                                    .as_ref()
                                    .is_some_and(|h| !h.is_finished());
                            if idle_and_cold {
                                g.realtime_connecting = true;
                            }
                            idle_and_cold
                        };
                        if should_prewarm_rt {
                            info!("Pre-warming Realtime WS session");
                            this.spawn_realtime_connect(voice_cfg).await;
                        }
                    }
                }
                Err(err) => {
                    warn!("OpenCode voice session warmup failed (will retry on first turn): {err}")
                }
            }
        });
    }

    fn transition_locked(&self, g: &mut FsmInner, new_state: FsmState, turn_id: Option<String>) {
        let prev = g.state;
        g.state = new_state;
        let now = Instant::now();
        if new_state == FsmState::Idle {
            g.idle_since = now;
            g.active_turn_id = None;
            g.local_vad_speech_active = false;
        } else {
            Self::cancel_idle_coordinator_locked(g);
            if new_state == FsmState::Listening {
                g.local_vad_speech_active = false;
            }
            if let Some(tid) = turn_id {
                g.active_turn_id = Some(tid);
            }
        }
        {
            let mut mirror = self.state_mirror.write().unwrap();
            mirror.state = new_state;
            if new_state == FsmState::Idle {
                mirror.idle_since = g.idle_since;
                mirror.web_live_speech_active = false;
            } else if new_state == FsmState::Listening {
                mirror.quiet_listening_since = now;
                mirror.web_live_speech_active = false;
            }
        }
        self.state_store.set_fsm_state(
            new_state.as_str(),
            if new_state == FsmState::Idle {
                Some(None)
            } else {
                Some(g.active_turn_id.clone())
            },
        );
        if prev != new_state {
            info!("Dialogue FSM: {} -> {}", prev.as_str(), new_state.as_str());
            if let Some(tx) = &g.web_live_tx {
                let _ = tx.send(WebVoiceOutEvent::State {
                    state: new_state.as_str().to_ascii_lowercase(),
                });
            }
        }
    }

    async fn is_web_live_active(&self) -> bool {
        self.inner.lock().await.web_live_tx.is_some()
    }

    /// Audio target of the most recent user interaction (Station 2, a specific Web Live
    /// Voice session, or silent Web Chat/Voice). Used by background tasks and watches so
    /// completions never play on Station 2 if the user asked from another device.
    pub async fn last_user_audio_target(&self) -> ResponseAudioTarget {
        self.inner.lock().await.last_user_audio_target
    }

    fn current_web_live_target_locked(g: &FsmInner) -> Option<ResponseAudioTarget> {
        g.web_live_session_id
            .filter(|_| g.web_live_tx.is_some())
            .map(ResponseAudioTarget::WebLive)
    }

    fn can_deliver_audio_locked(g: &FsmInner, target: ResponseAudioTarget) -> bool {
        match target {
            ResponseAudioTarget::Station => true,
            ResponseAudioTarget::WebLive(sid) => {
                g.web_live_session_id == Some(sid) && g.web_live_tx.is_some()
            }
            ResponseAudioTarget::None => false,
        }
    }

    /// Resolve a deferred audio target (proactive delegation reply, background task, T3 watch,
    /// approval prompt):
    /// - `Station` routes to an active Web Live session if one is currently open (keeping
    ///   Station 2 silent while Web Live Mic is on), otherwise to Station 2.
    /// - `WebLive(_)` routes to whichever Web Live session is currently open on the user's
    ///   device (including if they unlocked and re-opened Live Mic), or `None` if closed —
    ///   NEVER falling back to Station 2.
    /// - `None` stays `None`.
    fn resolve_deferred_audio_target_locked(
        g: &FsmInner,
        target: ResponseAudioTarget,
    ) -> ResponseAudioTarget {
        match target {
            ResponseAudioTarget::Station => {
                Self::current_web_live_target_locked(g).unwrap_or(ResponseAudioTarget::Station)
            }
            ResponseAudioTarget::WebLive(_) => {
                Self::current_web_live_target_locked(g).unwrap_or(ResponseAudioTarget::None)
            }
            ResponseAudioTarget::None => ResponseAudioTarget::None,
        }
    }

    async fn publish_stream_start_for_target(
        &self,
        sample_rate: u32,
        target: ResponseAudioTarget,
    ) -> Option<(String, String, Option<tokio::sync::oneshot::Receiver<bool>>)> {
        match target {
            ResponseAudioTarget::None => None,
            ResponseAudioTarget::WebLive(sid) => {
                let mut g = self.inner.lock().await;
                if g.web_live_session_id == Some(sid) {
                    if let Some(tx) = g.web_live_tx.clone() {
                        let cid = format!("web:{}", Uuid::new_v4().simple());
                        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
                        if let Some(prev) = g.web_playback_done_tx.take() {
                            let _ = prev.send(false);
                        }
                        g.web_playback_done_tx = Some(done_tx);
                        let _ = tx.send(WebVoiceOutEvent::AudioStart { sample_rate });
                        return Some((cid, String::new(), Some(done_rx)));
                    }
                }
                info!(
                    session_id = sid,
                    "Suppressing streamed voice audio: originating web live session is disconnected"
                );
                None
            }
            ResponseAudioTarget::Station => {
                if let Some(web_target) = {
                    let g = self.inner.lock().await;
                    Self::current_web_live_target_locked(&g)
                } {
                    return Box::pin(self.publish_stream_start_for_target(sample_rate, web_target))
                        .await;
                }
                let (cid, url) = self.audio_publisher.create_stream_clip(sample_rate);
                Some((cid, url, None))
            }
        }
    }

    async fn publish_stream_chunk(&self, clip_id: &str, pcm16: Vec<u8>) {
        if clip_id.starts_with("web:") {
            let web_tx = self.inner.lock().await.web_live_tx.clone();
            if let Some(tx) = web_tx {
                let _ = tx.send(WebVoiceOutEvent::AudioChunk(pcm16));
            }
            return;
        }
        self.audio_publisher.push_pcm_chunk(clip_id, pcm16).await;
    }

    async fn publish_stream_finish(&self, clip_id: &str) {
        if clip_id.starts_with("web:") {
            let web_tx = self.inner.lock().await.web_live_tx.clone();
            if let Some(tx) = web_tx {
                let _ = tx.send(WebVoiceOutEvent::AudioEnd);
            }
            return;
        }
        self.audio_publisher.finish_clip(clip_id).await;
    }

    async fn publish_stream_abort(&self, clip_id: &str) {
        if clip_id.starts_with("web:") {
            let mut g = self.inner.lock().await;
            if let Some(tx) = &g.web_live_tx {
                let _ = tx.send(WebVoiceOutEvent::AudioAbort);
            }
            if let Some(done_tx) = g.web_playback_done_tx.take() {
                let _ = done_tx.send(false);
            }
            return;
        }
        self.audio_publisher.abort_clip(clip_id).await;
    }

    fn cancel_thinking_stt_grace_locked(g: &mut FsmInner) {
        g.station_stt_grace_gen = g.station_stt_grace_gen.wrapping_add(1);
        abort_join_handle_if_not_current(g.thinking_stt_grace_task.take());
        g.thinking_continuation_vad_session = None;
        g.thinking_continuation_buf.clear();
    }

    fn record_superseded_user_msg_locked(g: &mut FsmInner, msg_id: Option<String>) {
        if let Some(id) = msg_id.filter(|s| !s.trim().is_empty()) {
            if !g.superseded_user_msg_ids.iter().any(|prev| prev == &id) {
                if g.superseded_user_msg_ids.len() >= 16 {
                    g.superseded_user_msg_ids.pop_front();
                }
                g.superseded_user_msg_ids.push_back(id);
            }
        }
    }

    fn merge_interrupted_prefix(prefix: &str, continuation: &str) -> String {
        let p = prefix.trim();
        let c = continuation.trim();
        if p.is_empty() {
            return c.to_string();
        }
        if c.is_empty() {
            return p.to_string();
        }
        let p_low = p.to_lowercase();
        let c_low = c.to_lowercase();
        if c_low.starts_with(&p_low) {
            return c.to_string();
        }
        if p_low.ends_with(&c_low) {
            return p.to_string();
        }
        format!("{p} {c}")
    }

    fn format_front_history_rows(
        rows: Vec<crate::db::MessageWithToolCalls>,
        superseded_ids: &VecDeque<String>,
    ) -> Vec<FrontHistoryMessage> {
        rows.into_iter()
            .filter(|m| {
                matches!(m.message.role.as_str(), "user" | "assistant")
                    && !matches!(
                        m.message.kind.as_deref(),
                        Some("system_notice") | Some("task_event") | Some("thread_divider")
                    )
                    && !superseded_ids.iter().any(|id| id == &m.message.id)
            })
            .map(|m| {
                let content = m.message.content;
                let tool_annotation =
                    if m.message.role == "assistant" && !content.trim().is_empty() {
                        if m.tool_calls.is_empty() {
                            Some("[no_tool_called]".to_string())
                        } else {
                            let mut names: Vec<&str> = Vec::new();
                            for tc in &m.tool_calls {
                                let n = tc.name.trim();
                                if !n.is_empty() && !names.contains(&n) {
                                    names.push(n);
                                    if names.len() >= 4 {
                                        break;
                                    }
                                }
                            }
                            if names.is_empty() {
                                Some("[no_tool_called]".to_string())
                            } else {
                                Some(format!("[tool: {}]", names.join(", ")))
                            }
                        }
                    } else {
                        None
                    };
                FrontHistoryMessage {
                    role: m.message.role,
                    content,
                    tool_annotation,
                }
            })
            .collect()
    }

    fn spawn_thinking_stt_grace_timer_locked(self: &Arc<Self>, g: &mut FsmInner) -> u64 {
        g.station_stt_grace_gen = g.station_stt_grace_gen.wrapping_add(1);
        let gen = g.station_stt_grace_gen;
        abort_join_handle_if_not_current(g.thinking_stt_grace_task.take());
        let this = Arc::clone(self);
        g.thinking_stt_grace_task = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(EARLY_THINKING_STT_GRACE_MS)).await;
            let should_flush = {
                let g2 = this.inner.lock().await;
                g2.station_stt_grace_gen == gen
                    && g2.state == FsmState::Thinking
                    && g2.station_stt_deferred_pending
                    && !g2.station_stt_end_sent
            };
            if should_flush {
                this.flush_deferred_station_stt_end().await;
            }
        }));
        gen
    }

    async fn flush_deferred_db_user_msg(&self) {
        let _guard = self.db_user_flush_lock.lock().await;
        let pending = self.inner.lock().await.deferred_db_user_msg.take();
        let Some((msg, bump)) = pending else {
            return;
        };
        if let Some(db) = self.db() {
            if let Err(err) = db.insert_message(msg, Some(bump)).await {
                warn!("Failed to persist deferred user message to SQLite: {err}");
            }
        }
    }

    async fn flush_deferred_station_stt_end(&self) {
        let should_send = {
            let mut g = self.inner.lock().await;
            Self::cancel_thinking_stt_grace_locked(&mut g);
            if g.station_stt_deferred_pending && !g.station_stt_end_sent && g.web_live_tx.is_none()
            {
                g.station_stt_deferred_pending = false;
                g.station_stt_end_sent = true;
                true
            } else {
                g.station_stt_deferred_pending = false;
                false
            }
        };
        if should_send {
            self.station.send_stt_end("").await;
        }
        self.flush_deferred_db_user_msg().await;
    }

    async fn send_station_stt_end(&self, text: &str) {
        let is_web_live = {
            let mut g = self.inner.lock().await;
            Self::cancel_thinking_stt_grace_locked(&mut g);
            g.station_stt_deferred_pending = false;
            g.station_stt_end_sent = true;
            g.web_live_tx.is_some()
        };
        if !is_web_live {
            self.station.send_stt_end(text).await;
        }
    }

    fn cancel_followup_locked(g: &mut FsmInner) {
        abort_join_handle_if_not_current(g.followup_task.take());
    }

    fn cancel_realtime_watchdog_locked(g: &mut FsmInner) {
        abort_join_handle_if_not_current(g.realtime_watchdog_task.take());
    }

    /// No realtime watchdog is guarding the current turn (none armed, or it already exited).
    fn realtime_watchdog_idle_locked(g: &FsmInner) -> bool {
        g.realtime_watchdog_task
            .as_ref()
            .is_none_or(JoinHandle::is_finished)
    }

    fn cancel_realtime_idle_locked(g: &mut FsmInner) {
        Self::cancel_idle_coordinator_locked(g);
    }

    async fn set_ducking(&self, active: bool) {
        let changed = {
            let mut g = self.inner.lock().await;
            if g.ducked == active {
                false
            } else {
                g.ducked = active;
                true
            }
        };
        if !changed {
            return;
        }
        self.state_store.update_media(|m| m.ducking_active = active);
        if let Some(cb) = &self.on_ducking {
            cb(active).await;
        }
    }

    fn policy_from_settings(s: &DialogueRuntimeSettings) -> DialogueContinuationPolicy {
        DialogueContinuationPolicy {
            mode: s.mode,
            closing_ack_mode: s.closing_ack_mode,
            follow_up_min_sec: s.follow_up_min_sec,
            follow_up_base_sec: s.follow_up_base_sec,
            follow_up_ask_bonus_sec: s.follow_up_ask_bonus_sec,
            follow_up_max_sec: s.follow_up_max_sec,
            follow_up_vad_threshold: s.follow_up_vad_threshold,
            follow_up_vad_min_speech_ms: s.follow_up_vad_min_speech_ms,
            ..DialogueContinuationPolicy::default()
        }
    }

    fn listening_vad_options(voice: &VoiceConfig) -> VadResetOptions {
        VadResetOptions {
            threshold: Some(voice.vad_threshold as f32),
            min_speech_ms: Some(voice.vad_min_speech_ms),
            silence_end_ms: Some(voice.vad_silence_end_ms),
            no_speech_timeout_sec: Some(voice.vad_no_speech_timeout_sec as f32),
        }
    }

    fn follow_up_vad_options(
        policy: &DialogueContinuationPolicy,
        voice: &VoiceConfig,
        window_sec: f32,
    ) -> VadResetOptions {
        VadResetOptions {
            threshold: Some(policy.follow_up_vad_threshold),
            min_speech_ms: Some(policy.follow_up_vad_min_speech_ms),
            silence_end_ms: Some(voice.vad_silence_end_ms),
            no_speech_timeout_sec: Some(window_sec + 1.0),
        }
    }

    fn sync_dialogue_metrics_locked(&self, g: &FsmInner) {
        let mode_str = match g.policy.mode {
            DialogueMode::Continuous => "continuous",
            DialogueMode::QuestionOnly => "question_only",
            DialogueMode::Off => "off",
        };
        let close_reason_str = g.session_state.last_close_reason.map(|r| match r {
            CloseReason::ExplicitClosing => "explicit_closing".to_string(),
            CloseReason::SoftClosing => "soft_closing".to_string(),
            CloseReason::LlmEnded => "llm_ended".to_string(),
            CloseReason::SilenceTimeout => "silence_timeout".to_string(),
            CloseReason::NoiseRejected => "noise_rejected".to_string(),
            CloseReason::LocalCommandOneShot => "local_command_one_shot".to_string(),
            CloseReason::ModeOff => "mode_off".to_string(),
            CloseReason::BargeInReset => "barge_in_reset".to_string(),
        });
        self.state_store.set_dialogue_metrics(
            mode_str,
            g.session_state.turn_count,
            g.session_state.last_score,
            g.session_state.last_window_sec,
            close_reason_str,
        );
    }

    pub async fn dialogue_settings(&self) -> DialogueRuntimeSettings {
        *self.dialogue_settings.read().unwrap()
    }

    pub async fn set_dialogue_settings(&self, settings: DialogueRuntimeSettings) {
        *self.dialogue_settings.write().unwrap() = settings;
        let policy = Self::policy_from_settings(&settings);
        {
            let mut g = self.inner.lock().await;
            g.policy = policy;
            if g.session_state.turn_count == 0 {
                g.session_state.last_window_sec = settings.follow_up_base_sec;
                g.followup_window_sec = settings.follow_up_base_sec;
            }
            self.sync_dialogue_metrics_locked(&g);
        }
        self.opencode
            .set_approval_inner_timeout(Some(settings.approval_timeout_sec))
            .await;
    }

    async fn return_to_idle(&self) {
        self.return_to_idle_with_reason(None).await;
    }

    async fn return_to_idle_with_reason(&self, reason: Option<CloseReason>) {
        self.return_to_idle_inner_with_reason(true, reason).await;
    }

    async fn return_to_idle_inner(&self, abort_watchdog: bool) {
        self.return_to_idle_inner_with_reason(abort_watchdog, None)
            .await;
    }

    async fn return_to_idle_inner_with_reason(
        &self,
        abort_watchdog: bool,
        reason: Option<CloseReason>,
    ) {
        let (need_rt_idle_teardown, is_web_live, send_pending_stt_end) = {
            let mut g = self.inner.lock().await;
            Self::cancel_followup_locked(&mut g);
            Self::cancel_thinking_stt_grace_locked(&mut g);
            if abort_watchdog {
                Self::cancel_realtime_watchdog_locked(&mut g);
            }
            if let Some(done_tx) = g.web_playback_done_tx.take() {
                let _ = done_tx.send(false);
            }
            if g.process_audio_task
                .as_ref()
                .is_some_and(|h| h.is_finished())
            {
                g.process_audio_task = None;
            }
            if g.tts_worker_task.as_ref().is_some_and(|h| h.is_finished()) {
                g.tts_worker_task = None;
            }
            if g.voice_front_task.as_ref().is_some_and(|h| h.is_finished()) {
                g.voice_front_task = None;
            }
            abort_join_handle_if_not_current(g.turn_guard_task.take());
            let was_local_fallback = g.realtime_local_fallback_active;
            g.realtime_turn_active = false;
            g.realtime_local_fallback_active = false;
            if was_local_fallback {
                Self::refresh_post_fallback_suppression_locked(&mut g, Instant::now());
            }
            g.phrase_tx = None;
            g.active_opencode_turn_epoch = None;
            g.active_opencode_seen_ids.clear();
            g.realtime_response_started = false;
            g.realtime_speech_detected = false;
            g.realtime_last_speech_at = None;
            g.realtime_transcript_activity_at = None;
            g.realtime_user_transcript_done = false;
            g.realtime_speech_gate.reset();
            g.realtime_audio_frames = 0;
            g.realtime_raw_peak = 0;
            g.realtime_user_transcript.clear();
            g.realtime_user_recorded = false;
            g.realtime_local_cmd_handled = false;
            g.realtime_turn_delegated = false;
            g.realtime_filler_turn = false;
            g.assistant_full_text.clear();
            g.pending_stt_ms = None;
            g.current_turn_stt_ms = None;
            g.current_turn_llm_ms = None;
            g.came_from_followup = false;
            g.followup_started_at = None;
            g.completed_realtime_turn = None;
            g.current_is_local_command = false;
            g.web_ptt_held = false;
            g.web_ptt_deferred_finalize = false;
            let send_stt = g.station_stt_deferred_pending
                && !g.station_stt_end_sent
                && g.web_live_tx.is_none();
            g.station_stt_deferred_pending = false;
            g.station_stt_end_sent = true;
            g.pending_thinking_audio = None;
            g.interrupted_thinking_prefix = None;
            g.current_turn_user_msg_id = None;
            g.deferred_db_user_msg = None;
            g.voice_front_delegated = false;
            g.post_delegation_followup = false;
            g.session_state.turn_count = 0;
            g.session_state.consecutive_rejected = 0;
            g.session_state.last_assistant_act = None;
            g.session_state.last_user_act = None;
            if let Some(r) = reason {
                g.session_state.last_close_reason = Some(r);
            }
            self.sync_dialogue_metrics_locked(&g);
            self.transition_locked(&mut g, FsmState::Idle, None);
            if Self::has_active_realtime_locked(&g)
                && !g
                    .idle_coordinator_task
                    .as_ref()
                    .is_some_and(|h| !h.is_finished())
            {
                g.realtime_idle_anchor = Instant::now();
            }
            (false, g.web_live_tx.is_some(), send_stt)
        };
        let _ = need_rt_idle_teardown;
        self.state_store.clear_active_turn();
        if send_pending_stt_end {
            self.station.send_stt_end("").await;
        }
        if !is_web_live {
            self.set_ducking(false).await;
            self.station.send_run_end().await;
            self.station.set_wake_sound(true).await;
        }
        self.sync_background_work_led().await;
        if self.state() == FsmState::Idle {
            if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade) {
                this.schedule_idle_coordinator().await;
            }
        }
    }

    // --- Entry points from Pulsar / ESPHome ---

    pub async fn handle_wake_or_start(self: &Arc<Self>, is_wake_word: bool) -> Option<u32> {
        let _wake_guard = self.wake_lock.lock().await;

        let followup_voice_cfg = self.voice_config.lock().await.clone();
        let followup_resume = {
            let mut g = self.inner.lock().await;
            if g.state == FsmState::FollowUp && !is_wake_word {
                let sid = Uuid::new_v4();
                g.session_id = sid;
                g.session_state.session_id = sid.to_string();
                g.audio_buffer.clear();
                g.utterance_finalized = false;
                g.utterance_started_at = Some(Instant::now());
                g.response_started_at = None;
                g.pending_stt_ms = None;
                g.current_turn_delegation_ms = None;
                g.realtime_response_started = false;
                g.realtime_speech_detected = false;
                g.realtime_last_speech_at = None;
                g.realtime_transcript_activity_at = None;
                g.realtime_user_transcript_done = false;
                g.realtime_speech_gate.reset();
                g.realtime_audio_frames = 0;
                g.realtime_raw_peak = 0;
                g.realtime_user_transcript.clear();
                g.realtime_user_recorded = false;
                g.realtime_local_cmd_handled = false;
                let was_local_fallback = g.realtime_local_fallback_active;
                g.realtime_local_fallback_active = false;
                if was_local_fallback {
                    Self::refresh_post_fallback_suppression_locked(&mut g, Instant::now());
                }
                g.realtime_turn_delegated = false;
                g.realtime_delegation_completed_at = None;
                g.realtime_filler_turn = false;
                g.voice_thread_compact_turn_pending = false;
                g.station_stt_end_sent = g.web_live_tx.is_some();
                g.station_stt_deferred_pending = false;
                g.voice_front_delegated = false;
                g.post_delegation_followup = false;
                let has_rt = Self::has_active_realtime_locked(&g);
                if has_rt {
                    Self::clear_realtime_pending_audio_locked(&g);
                    g.realtime_turn_active = true;
                }
                let rem_or_window = g
                    .followup_started_at
                    .map(|s| (g.followup_window_sec - s.elapsed().as_secs_f32()).max(0.5))
                    .unwrap_or(g.followup_window_sec);
                let vad_opts =
                    Self::follow_up_vad_options(&g.policy, &followup_voice_cfg, rem_or_window);
                Some((sid, has_rt, vad_opts))
            } else {
                None
            }
        };

        if let Some((sid, has_rt, vad_opts)) = followup_resume {
            if !has_rt {
                if let Err(err) = self
                    .ml
                    .vad_reset_with_options(&sid.to_string(), vad_opts)
                    .await
                {
                    warn!("VAD reset failed in FollowUp resume: {err}");
                }
            }
            let still_valid = {
                let g = self.inner.lock().await;
                g.state == FsmState::FollowUp && g.session_id == sid
            };
            return if still_valid { Some(0) } else { None };
        }

        let (
            need_abort,
            recycle_stale_idle,
            prev_audio_task,
            new_session_id,
            is_awaiting_approval,
            preserved_prior_audio,
        ) = {
            let mut g = self.inner.lock().await;
            Self::cancel_followup_locked(&mut g);
            Self::cancel_thinking_stt_grace_locked(&mut g);
            Self::cancel_realtime_idle_locked(&mut g);
            Self::cancel_voice_thread_maintenance_locked(&mut g);
            g.voice_thread_compact_turn_pending = false;
            g.station_stt_deferred_pending = false;
            g.station_stt_end_sent = g.web_live_tx.is_some();
            self.bump_turn_seq_locked(&mut g);
            let sid = Uuid::new_v4();
            g.session_id = sid;
            let prev_audio = g.process_audio_task.take();
            let early_thinking_merge = g.state == FsmState::Thinking
                && !g.first_audio_seen
                && !g.voice_front_delegated
                && !g.realtime_turn_active;
            let mut preserved_audio: Option<Vec<u8>> = None;
            if early_thinking_merge {
                let prefix_opt = g
                    .current_turn_user_text
                    .take()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let prev_user_msg_id = g.current_turn_user_msg_id.take();
                let had_deferred_db = g.deferred_db_user_msg.take().is_some();
                if let Some(prefix) = prefix_opt {
                    if !had_deferred_db {
                        // shortcut: db.rs is outside file ownership, so post-grace (>1.5s) wake-word merges filter the superseded row from VoiceFront history instead of running SQL UPDATE
                        Self::record_superseded_user_msg_locked(&mut g, prev_user_msg_id.clone());
                    }
                    let (merged_prefix, merged_transcript_id, can_reuse_db_id) =
                        match g.interrupted_thinking_prefix.take() {
                            Some((old_p, ts, old_id, old_can_reuse))
                                if ts.elapsed() <= INTERRUPTED_THINKING_MERGE_MAX_AGE =>
                            {
                                let merged = Self::merge_interrupted_prefix(&old_p, &prefix);
                                match old_id {
                                    Some(id) => (merged, Some(id), old_can_reuse),
                                    None => (merged, prev_user_msg_id, had_deferred_db),
                                }
                            }
                            _ => (prefix, prev_user_msg_id, had_deferred_db),
                        };
                    g.interrupted_thinking_prefix = Some((
                        merged_prefix,
                        Instant::now(),
                        merged_transcript_id,
                        can_reuse_db_id,
                    ));
                    g.pending_thinking_audio = None;
                } else {
                    preserved_audio = g.pending_thinking_audio.take();
                }
                info!("Early Thinking wake/interrupt: preserving prefix/audio for speech continuation");
            } else {
                g.interrupted_thinking_prefix = None;
                g.pending_thinking_audio = None;
                g.current_turn_user_msg_id = None;
                g.deferred_db_user_msg = None;
            }
            let abort = matches!(g.state, FsmState::Thinking | FsmState::Speaking);
            let mut recycle_stale = false;
            if abort {
                info!("Barge-in triggered during {}", g.state.as_str());
            } else if g.realtime_stale_response_in_flight && Self::has_active_realtime_locked(&g) {
                recycle_stale = true;
                g.realtime_stale_response_in_flight = false;
                g.realtime_ignore_audio_until = None;
                g.realtime_suppress_until_turn_done = false;
            } else {
                g.realtime_ignore_audio_until = None;
                g.realtime_suppress_until_turn_done = false;
                g.realtime_stale_response_in_flight = false;
            }
            (
                abort,
                recycle_stale,
                prev_audio,
                sid,
                g.state == FsmState::AwaitingApproval,
                preserved_audio,
            )
        };

        abort_and_await_if_not_current(prev_audio_task).await;

        if recycle_stale_idle {
            warn!(
                "Recycling Realtime WS session on wake after stale response in Idle"
            );
            self.shutdown_realtime_inner(None, true, true, false).await;
        }

        if need_abort {
            self.abort_active_response(true, true).await;
            let recycle_stale = {
                let mut g = self.inner.lock().await;
                let stale = g.realtime_local_fallback_active
                    && g.realtime_stale_response_in_flight
                    && Self::has_active_realtime_locked(&g);
                Self::clear_realtime_pending_audio_locked(&g);
                g.realtime_delegation_in_flight = false;
                g.realtime_active_delegation_ids.clear();
                g.realtime_delegation_started_at = None;
                g.realtime_delegation_completed_at = None;
                g.realtime_turn_delegated = false;
                g.realtime_proactive_allowed_until = None;
                g.realtime_filler_turn = false;
                g.pending_delegation_user = None;
                g.realtime_user_ts_ms = None;
                g.realtime_user_msg_id = None;
                g.current_turn_delegation_ms = None;
                g.realtime_turn_active = false;
                g.realtime_local_fallback_active = false;
                g.realtime_response_started = false;
                g.realtime_speech_detected = false;
                g.realtime_last_speech_at = None;
                g.realtime_transcript_activity_at = None;
                g.realtime_user_transcript_done = false;
                g.realtime_speech_gate.reset();
                g.realtime_audio_frames = 0;
                g.realtime_raw_peak = 0;
                g.realtime_user_transcript.clear();
                g.realtime_user_recorded = false;
                g.realtime_local_cmd_handled = false;
                g.realtime_suppress_until_turn_done = false;
                g.realtime_stale_response_in_flight = false;
                if !stale && Self::has_active_realtime_locked(&g) {
                    if let Some(sess) = &g.realtime_session {
                        let _ = sess.send_response_cancel();
                    }
                    g.realtime_ignore_audio_until = Some(
                        Instant::now() + Duration::from_millis(REALTIME_TRAILING_AUDIO_SUPPRESS_MS),
                    );
                }
                stale
            };
            if recycle_stale {
                warn!(
                    "Recycling Realtime WS session on barge-in after stale response overlapped local fallback"
                );
                self.shutdown_realtime_inner(None, true, true, false).await;
            }
        }

        let voice_cfg = self.voice_config.lock().await.clone();
        let is_realtime_mode =
            voice_cfg.pipeline_mode == VoicePipelineMode::Realtime && !is_awaiting_approval;
        let mut realtime_ready = false;
        let mut should_spawn_connect = false;
        if is_realtime_mode {
            let (has_warm, already_connecting, is_connected) = {
                let mut g = self.inner.lock().await;
                abort_join_handle_if_not_current(g.realtime_reconnect_task.take());
                g.realtime_reconnect_attempts = 0;
                g.realtime_reconnect_pending = false;
                let warm = Self::has_active_realtime_locked(&g);
                let conn_in_flight =
                    !warm && g.realtime_connect_task.as_ref().is_some_and(|h| !h.is_finished());
                if !warm {
                    g.realtime_connecting = true;
                    g.realtime_pending_audio.clear();
                } else {
                    Self::clear_realtime_pending_audio_locked(&g);
                    g.realtime_connecting = false;
                }
                (warm, conn_in_flight, g.realtime_connected)
            };
            if has_warm {
                self.state_store.update_voice(|v| {
                    v.realtime_status = if is_connected {
                        "connected".to_string()
                    } else {
                        "connecting".to_string()
                    };
                });
            } else {
                self.state_store
                    .update_voice(|v| v.realtime_status = "connecting".to_string());
                should_spawn_connect = !already_connecting;
            }
            realtime_ready = true;
        }

        if !realtime_ready {
            if let Err(err) = self
                .ml
                .vad_reset_with_options(
                    &new_session_id.to_string(),
                    Self::listening_vad_options(&voice_cfg),
                )
                .await
            {
                warn!("VAD reset failed: {err}");
            }
        }

        {
            let mut g = self.inner.lock().await;
            Self::cancel_realtime_watchdog_locked(&mut g);
            g.came_from_followup = false;
            g.followup_started_at = None;
            g.completed_realtime_turn = None;
            if need_abort {
                g.session_state.last_close_reason = Some(CloseReason::BargeInReset);
            }
            g.session_state.session_id = new_session_id.to_string();
            if let Some(mut prior) = preserved_prior_audio {
                if prior.len() > 1_536_000 {
                    prior.truncate(1_536_000);
                }
                g.audio_buffer = prior;
            } else {
                g.audio_buffer.clear();
            }
            g.utterance_finalized = false;
            g.web_ptt_deferred_finalize = false;
            g.station_stt_end_sent = g.web_live_tx.is_some();
            g.station_stt_deferred_pending = false;
            g.voice_front_delegated = false;
            g.post_delegation_followup = false;
            g.utterance_started_at = Some(Instant::now());
            g.response_started_at = None;
            g.pending_stt_ms = None;
            let target = Self::current_web_live_target_locked(&g)
                .unwrap_or(ResponseAudioTarget::Station);
            g.turn_audio_target = target;
            g.last_user_audio_target = target;
            g.realtime_delegation_target = target;
            g.realtime_turn_active = realtime_ready;
            g.realtime_local_fallback_active = false;
            g.realtime_response_started = false;
            g.realtime_speech_detected = false;
            g.realtime_last_speech_at = None;
            g.realtime_transcript_activity_at = None;
            g.realtime_user_transcript_done = false;
            g.realtime_speech_gate.reset();
            g.realtime_audio_frames = 0;
            g.realtime_raw_peak = 0;
            g.realtime_user_transcript.clear();
            g.realtime_user_recorded = false;
            g.realtime_local_cmd_handled = false;
            g.realtime_turn_delegated = false;
            g.realtime_delegation_completed_at = None;
            g.realtime_proactive_allowed_until = None;
            g.realtime_filler_turn = false;
            g.pending_delegation_user = None;
            g.realtime_user_ts_ms = None;
            g.realtime_user_msg_id = None;
            g.current_turn_delegation_ms = None;
            g.assistant_full_text.clear();
            g.first_audio_seen = false;
            if g.state != FsmState::AwaitingApproval {
                self.transition_locked(&mut g, FsmState::Listening, None);
            }
        }
        // Kick off cold Realtime WS connect and watchdog before ducking/wake-sound RPCs
        // so SDP exchange runs in parallel with browser-audio-bridge / Pulsar I/O.
        if should_spawn_connect {
            self.spawn_realtime_connect(voice_cfg).await;
        }
        if realtime_ready {
            self.arm_realtime_watchdog(false).await;
        }

        if !self.is_web_live_active().await {
            self.sync_background_work_led().await;
            self.set_ducking(true).await;
            if is_wake_word {
                // Pulsar has already played spotter_start.mp3 on the wake-word; suppress
                // further wake_sound chimes for the duration of this dialogue session.
                self.station.set_wake_sound(false).await;
            }
        }
        Some(0)
    }

    /// Start a full-duplex live microphone session from the Web UI (same pipeline as Station 2).
    /// While active, Station 2 stays silent and all assistant audio streams to the returned channel.
    pub async fn start_web_live_session(
        self: &Arc<Self>,
    ) -> (u64, mpsc::UnboundedReceiver<WebVoiceOutEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let session_id = {
            let mut g = self.inner.lock().await;
            g.web_live_next_id = g.web_live_next_id.saturating_add(1);
            let sid = g.web_live_next_id;
            if let Some(prev_done) = g.web_playback_done_tx.take() {
                let _ = prev_done.send(false);
            }
            g.web_live_tx = Some(tx.clone());
            g.web_live_session_id = Some(sid);
            g.web_ptt_held = false;
            g.web_ptt_deferred_finalize = false;
            self.state_mirror.write().unwrap().web_live_active = true;
            if let Some(sess) = &g.realtime_session {
                sess.set_bypass_agc(true);
            }
            sid
        };
        let _ = self.handle_wake_or_start(false).await;
        let current_state = self.state().as_str().to_ascii_lowercase();
        let _ = tx.send(WebVoiceOutEvent::State {
            state: current_state,
        });
        (session_id, rx)
    }

    /// Stop an active Web UI live microphone session.
    ///
    /// If OpenCode is currently thinking (`Thinking` or `realtime_delegation_in_flight`), OpenCode is
    /// NOT interrupted — the turn continues silently in the background so its tools complete and
    /// its text reply is saved to the transcript without ever speaking on Station 2.
    pub async fn stop_web_live_session(self: &Arc<Self>, session_id: u64) {
        enum TeardownMode {
            NotOwner,
            ConvertThinkingToSilent {
                clip_id: Option<String>,
                tts_task: Option<JoinHandle<()>>,
                ann_task: Option<JoinHandle<()>>,
            },
            ReturnIdle {
                interrupt_opencode: bool,
                was_ducked: bool,
            },
        }

        let mode = {
            let mut g = self.inner.lock().await;
            if g.web_live_session_id != Some(session_id) {
                TeardownMode::NotOwner
            } else {
                g.web_live_tx = None;
                g.web_live_session_id = None;
                g.web_ptt_held = false;
                g.web_ptt_deferred_finalize = false;
                {
                    let mut m = self.state_mirror.write().unwrap();
                    m.web_live_active = false;
                    m.web_live_speech_active = false;
                }
                if let Some(sess) = &g.realtime_session {
                    sess.set_bypass_agc(false);
                }
                if let Some(done_tx) = g.web_playback_done_tx.take() {
                    let _ = done_tx.send(false);
                }
                if g.state == FsmState::Thinking {
                    g.current_turn_speak = false;
                    g.turn_audio_target = ResponseAudioTarget::None;
                    if let Some(tx) = g.phrase_tx.take() {
                        let _ = tx.send(None);
                    }
                    TeardownMode::ConvertThinkingToSilent {
                        clip_id: g.active_clip_id.take(),
                        tts_task: g.tts_worker_task.take(),
                        ann_task: g.announce_task.take(),
                    }
                } else {
                    let keep_delegation_alive = g.realtime_delegation_in_flight;
                    TeardownMode::ReturnIdle {
                        interrupt_opencode: !keep_delegation_alive,
                        was_ducked: g.ducked,
                    }
                }
            }
        };

        match mode {
            TeardownMode::NotOwner => {}
            TeardownMode::ConvertThinkingToSilent {
                clip_id,
                tts_task,
                ann_task,
            } => {
                for h in [&tts_task, &ann_task].into_iter().flatten() {
                    if !is_current_task(h) {
                        h.abort();
                    }
                }
                if let Some(cid) = clip_id {
                    self.publish_stream_abort(&cid).await;
                }
                abort_and_await_if_not_current(tts_task).await;
                abort_and_await_if_not_current(ann_task).await;
            }
            TeardownMode::ReturnIdle {
                interrupt_opencode,
                was_ducked,
            } => {
                self.abort_active_response(interrupt_opencode, true).await;
                if was_ducked {
                    self.return_to_idle().await;
                } else {
                    // Web live session never ducked or started a Station 2 voice run; transition
                    // to Idle cleanly without sending extraneous run_end RPCs to Station 2.
                    let need_rt_idle = {
                        let mut g = self.inner.lock().await;
                        Self::cancel_followup_locked(&mut g);
                        Self::cancel_realtime_watchdog_locked(&mut g);
                        g.realtime_turn_active = false;
                        g.realtime_local_fallback_active = false;
                        g.realtime_response_started = false;
                        g.realtime_speech_detected = false;
                        g.realtime_last_speech_at = None;
                        g.realtime_transcript_activity_at = None;
                        g.realtime_user_transcript_done = false;
                        g.realtime_speech_gate.reset();
                        g.realtime_audio_frames = 0;
                        g.realtime_raw_peak = 0;
                        g.realtime_user_transcript.clear();
                        g.realtime_user_recorded = false;
                        g.realtime_local_cmd_handled = false;
                        g.realtime_turn_delegated = false;
                        g.realtime_filler_turn = false;
                        g.phrase_tx = None;
                        g.assistant_full_text.clear();
                        g.session_state.turn_count = 0;
                        g.session_state.consecutive_rejected = 0;
                        self.sync_dialogue_metrics_locked(&g);
                        self.transition_locked(&mut g, FsmState::Idle, None);
                        if Self::has_active_realtime_locked(&g) {
                            g.realtime_idle_anchor = Instant::now();
                        }
                        true
                    };
                    if interrupt_opencode {
                        self.state_store.clear_active_turn();
                    }
                    self.sync_background_work_led().await;
                    if need_rt_idle && self.state() == FsmState::Idle {
                        self.schedule_idle_coordinator().await;
                    }
                }
                self.after_return_to_idle_realtime().await;
            }
        }
    }

    /// Feed a 16 kHz mono PCM16 audio frame from the active Web UI live microphone session.
    pub async fn handle_web_audio_frame(
        self: &Arc<Self>,
        session_id: u64,
        pcm16_frame: &[u8],
    ) {
        let (owned, is_idle, ptt_held) = {
            let g = self.inner.lock().await;
            (
                g.web_live_session_id == Some(session_id),
                g.state == FsmState::Idle,
                g.web_ptt_held,
            )
        };
        if !owned {
            return;
        }
        // If FSM returned to Idle while the user still has the live mic toggle ON,
        // automatically resume Listening on the first non-silent audio frame above room hum
        // (or immediately while PTT is actively held).
        if is_idle {
            if !ptt_held && pcm16_frame_peak(pcm16_frame) < 300 {
                return;
            }
            let _ = self.handle_wake_or_start(false).await;
        }
        self.handle_audio_frame_inner(pcm16_frame).await;
    }

    /// Track browser Push-to-Talk hold state (`{"type":"ptt_hold","active":bool}`).
    /// While held, Silero VAD `silence_end` auto-finalization is suppressed (keeping `max_utterance_sec`).
    /// Releasing PTT after a deferred `silence_end` finalizes the buffered utterance immediately.
    pub async fn set_web_ptt_held(self: &Arc<Self>, session_id: u64, active: bool) {
        let finalize_now = {
            let mut g = self.inner.lock().await;
            if g.web_live_session_id != Some(session_id) {
                return;
            }
            let was_held = std::mem::replace(&mut g.web_ptt_held, active);
            if active {
                g.web_ptt_deferred_finalize = false;
                None
            } else {
                let deferred = std::mem::take(&mut g.web_ptt_deferred_finalize);
                if was_held
                    && deferred
                    && !g.utterance_finalized
                    && !g.realtime_turn_active
                    && matches!(g.state, FsmState::Listening | FsmState::FollowUp)
                {
                    let raw = std::mem::take(&mut g.audio_buffer);
                    if raw.len() >= 3200 {
                        g.utterance_finalized = true;
                        g.came_from_followup = g.state == FsmState::FollowUp;
                        Self::cancel_followup_locked(&mut g);
                        g.response_started_at = Some(Instant::now());
                        self.transition_locked(&mut g, FsmState::Thinking, None);
                        Some((raw, g.turn_seq))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        };
        if let Some((raw, seq)) = finalize_now {
            self.spawn_process_recorded_audio(raw, seq).await;
        }
    }

    /// Notify FSM that the browser has finished playing the streamed assistant audio.
    pub async fn notify_web_playback_done(&self, session_id: u64) {
        let mut g = self.inner.lock().await;
        if g.web_live_session_id != Some(session_id) {
            return;
        }
        if let Some(tx) = g.web_playback_done_tx.take() {
            let _ = tx.send(true);
        }
    }

    /// Trigger an explicit barge-in from the Web UI live mic (stop playback and resume Listening).
    pub async fn interrupt_web_live_session(self: &Arc<Self>, session_id: u64) {
        {
            let g = self.inner.lock().await;
            if g.web_live_session_id != Some(session_id) {
                return;
            }
        }
        let _ = self.handle_wake_or_start(false).await;
    }

    fn resume_web_live_listening(self: Arc<Self>) -> BoxFuture<()> {
        Box::pin(async move {
            let _ = self.handle_wake_or_start(false).await;
        })
    }

    pub async fn handle_audio_frame(self: &Arc<Self>, pcm16_frame: &[u8]) {
        if self.is_web_live_active().await {
            return;
        }
        self.handle_audio_frame_inner(pcm16_frame).await;
    }

    async fn continue_speech_from_early_thinking(
        self: &Arc<Self>,
        expected_grace_gen: u64,
        cont_sid: Uuid,
    ) {
        let (
            clip_id,
            audio_task,
            vf_task,
            guard_task,
            tts_task,
            ann_task,
            interrupt_target,
        ) = {
            let mut g = self.inner.lock().await;
            if g.station_stt_grace_gen != expected_grace_gen
                || g.state != FsmState::Thinking
                || g.first_audio_seen
                || g.voice_front_delegated
                || g.station_stt_end_sent
                || !g.station_stt_deferred_pending
            {
                return;
            }
            let cont_buf = std::mem::take(&mut g.thinking_continuation_buf);
            Self::cancel_thinking_stt_grace_locked(&mut g);
            g.station_stt_deferred_pending = false;
            g.station_stt_end_sent = false;

            let prefix_opt = g
                .current_turn_user_text
                .take()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let prev_user_msg_id = g.current_turn_user_msg_id.take();
            let had_deferred_db = g.deferred_db_user_msg.take().is_some();
            let prior_audio = g.pending_thinking_audio.take();

            if let Some(prefix) = prefix_opt {
                if !had_deferred_db {
                    Self::record_superseded_user_msg_locked(&mut g, prev_user_msg_id.clone());
                }
                let (merged_prefix, merged_transcript_id, can_reuse_db_id) =
                    match g.interrupted_thinking_prefix.take() {
                        Some((old_p, ts, old_id, old_can_reuse))
                            if ts.elapsed() <= INTERRUPTED_THINKING_MERGE_MAX_AGE =>
                        {
                            let merged = Self::merge_interrupted_prefix(&old_p, &prefix);
                            match old_id {
                                Some(id) => (merged, Some(id), old_can_reuse),
                                None => (merged, prev_user_msg_id, had_deferred_db),
                            }
                        }
                        _ => (prefix, prev_user_msg_id, had_deferred_db),
                    };
                g.interrupted_thinking_prefix = Some((
                    merged_prefix,
                    Instant::now(),
                    merged_transcript_id,
                    can_reuse_db_id,
                ));
                g.audio_buffer = cont_buf;
            } else if let Some(mut prior) = prior_audio {
                let remaining = 1_536_000usize.saturating_sub(prior.len());
                if remaining > 0 {
                    let take = cont_buf.len().min(remaining);
                    prior.extend_from_slice(&cont_buf[..take]);
                }
                g.audio_buffer = prior;
            } else {
                g.audio_buffer = cont_buf;
            }

            self.bump_turn_seq_locked(&mut g);
            let clip_id = g.active_clip_id.take();
            let audio_task = g.process_audio_task.take();
            let vf_task = g.voice_front_task.take();
            let guard_task = g.turn_guard_task.take();
            let tts_task = g.tts_worker_task.take();
            let ann_task = g.announce_task.take();
            let thread_id = g.voice_thread_id.clone();
            let turn_id = g.active_turn_id.take();
            let was_opencode_turn = g.active_opencode_turn_epoch.take().is_some();
            if was_opencode_turn {
                g.retire_aborted_opencode_turn_ids(turn_id.as_deref());
            } else {
                g.active_opencode_seen_ids.clear();
            }
            for handle in [&guard_task, &vf_task, &audio_task, &tts_task, &ann_task]
                .into_iter()
                .flatten()
            {
                if !is_current_task(handle) {
                    handle.abort();
                }
            }
            if let Some(tx) = g.phrase_tx.take() {
                let _ = tx.send(None);
            }
            g.session_id = cont_sid;
            g.session_state.session_id = cont_sid.to_string();
            g.utterance_finalized = false;
            g.utterance_started_at = Some(Instant::now());
            g.response_started_at = None;
            g.pending_stt_ms = None;
            g.first_token_seen = false;
            g.first_audio_seen = false;
            g.voice_front_delegated = false;
            g.post_delegation_followup = false;
            g.assistant_full_text.clear();
            self.transition_locked(&mut g, FsmState::Listening, None);
            let interrupt_target = if was_opencode_turn {
                thread_id.zip(turn_id)
            } else {
                None
            };
            (
                clip_id,
                audio_task,
                vf_task,
                guard_task,
                tts_task,
                ann_task,
                interrupt_target,
            )
        };

        info!("Resumed speech detected during early Thinking grace window; continuing hands-free without closing Station mic");
        if let Some(cid) = clip_id {
            self.publish_stream_abort(&cid).await;
        }
        self.state_store.clear_active_turn();
        self.state_store
            .update_station(|st| st.led_state = "listening".to_string());
        abort_and_await_if_not_current(guard_task).await;
        abort_and_await_if_not_current(vf_task).await;
        abort_and_await_if_not_current(audio_task).await;
        abort_and_await_if_not_current(tts_task).await;
        abort_and_await_if_not_current(ann_task).await;
        if let Some((tid, _turn_id)) = interrupt_target {
            if self.opencode.is_connected() {
                if let Err(err) = self.opencode.interrupt_session(&tid).await {
                    warn!("Failed to interrupt OpenCode turn during early-Thinking speech continuation: {err}");
                }
            }
        }
    }

    async fn handle_audio_frame_inner(self: &Arc<Self>, pcm16_frame: &[u8]) {
        let (
            rt_input_gain,
            rt_agc_max_gain,
            rt_noise_gate_peak,
            local_vad_threshold,
            max_utterance_sec,
            voice_cfg_snapshot,
        ) = {
            let vc = self.voice_config.lock().await;
            (
                vc.realtime_input_gain,
                vc.realtime_agc_max_gain,
                vc.realtime_noise_gate_peak,
                vc.vad_threshold,
                vc.vad_max_utterance_sec,
                vc.clone(),
            )
        };

        // Hands-free early-Thinking continuation: while Station mic is kept open during the
        // 1.5s deferred grace window (before first audio or delegation), monitor incoming
        // frames for resumed speech so cut-off utterances merge seamlessly without repeating wake word.
        let early_thinking_probe = {
            let mut g = self.inner.lock().await;
            if g.state == FsmState::Thinking
                && !g.first_audio_seen
                && !g.voice_front_delegated
                && !g.station_stt_end_sent
                && g.station_stt_deferred_pending
                && !g.realtime_turn_active
                && g.web_live_tx.is_none()
            {
                g.thinking_continuation_buf.extend_from_slice(pcm16_frame);
                if g.thinking_continuation_buf.len() > EARLY_THINKING_PREROLL_MAX_BYTES {
                    let excess = g.thinking_continuation_buf.len() - EARLY_THINKING_PREROLL_MAX_BYTES;
                    g.thinking_continuation_buf.drain(0..excess);
                }
                let cont_sid = *g
                    .thinking_continuation_vad_session
                    .get_or_insert_with(Uuid::new_v4);
                Some((g.station_stt_grace_gen, cont_sid))
            } else {
                None
            }
        };
        if let Some((grace_gen, cont_sid)) = early_thinking_probe {
            let Ok(decision) = self.ml.vad_frame(&cont_sid.to_string(), pcm16_frame).await else {
                return;
            };
            let speech_resumed = {
                let g = self.inner.lock().await;
                g.station_stt_grace_gen == grace_gen
                    && g.state == FsmState::Thinking
                    && !g.first_audio_seen
                    && !g.voice_front_delegated
                    && !g.station_stt_end_sent
                    && g.station_stt_deferred_pending
                    && decision.state == VadState::Speaking
            };
            if speech_resumed {
                self.continue_speech_from_early_thinking(grace_gen, cont_sid)
                    .await;
            }
            return;
        }

        let (
            snap_seq,
            snap_session,
            _snap_state,
            rt_session,
            rt_active,
            rt_connecting,
            rt_has_active,
            rt_resp_started,
            started_at,
            need_arm_followup_watchdog,
        ) = {
            let mut g = self.inner.lock().await;
            if g.utterance_finalized {
                return;
            }
            if !matches!(
                g.state,
                FsmState::Listening | FsmState::FollowUp | FsmState::AwaitingApproval
            ) {
                return;
            }
            // Buffer PCM for local pipeline or buffered fallback (cap at ~48s @ 16kHz mono = 1.5MB)
            if g.audio_buffer.len() < 1_536_000 {
                g.audio_buffer.extend_from_slice(pcm16_frame);
            }
            let mut arm_followup_wd = false;
            if g.realtime_turn_active && !g.realtime_response_started {
                let frame_peak = pcm16_frame_peak(pcm16_frame);
                g.realtime_audio_frames = g.realtime_audio_frames.saturating_add(1);
                g.realtime_raw_peak = g.realtime_raw_peak.max(frame_peak);
                let (gate_gain, gate_agc_max, gate_noise_peak) = if g.web_live_tx.is_some() {
                    (1.0, 1.0, rt_noise_gate_peak.max(250))
                } else {
                    (rt_input_gain, rt_agc_max_gain, rt_noise_gate_peak)
                };
                if g.realtime_speech_gate.push_frame(
                    pcm16_frame,
                    gate_gain,
                    gate_agc_max,
                    gate_noise_peak,
                ) {
                    g.realtime_speech_detected = true;
                    g.realtime_last_speech_at = Some(Instant::now());
                    self.mark_web_live_speech_active(true);
                    if !g.realtime_stale_response_in_flight
                        && g.realtime_suppress_until_turn_done
                    {
                        g.realtime_ignore_audio_until = None;
                        g.realtime_suppress_until_turn_done = false;
                    }
                    if g.state == FsmState::FollowUp {
                        Self::cancel_followup_locked(&mut g);
                        if Self::realtime_watchdog_idle_locked(&g) {
                            arm_followup_wd = true;
                        }
                    }
                }
                if g.realtime_session.is_none() && g.realtime_connecting {
                    if g.realtime_pending_audio.len() >= MAX_PENDING_REALTIME_FRAMES {
                        g.realtime_pending_audio.pop_front();
                    }
                    g.realtime_pending_audio.push_back(pcm16_frame.to_vec());
                }
            }
            (
                g.turn_seq,
                g.session_id,
                g.state,
                g.realtime_session.clone(),
                g.realtime_turn_active,
                g.realtime_connecting,
                Self::has_active_realtime_locked(&g),
                g.realtime_response_started,
                g.utterance_started_at,
                arm_followup_wd,
            )
        };

        if need_arm_followup_watchdog {
            self.arm_realtime_watchdog(false).await;
        }

        if rt_active {
            if rt_resp_started {
                return;
            }
            let max_utt = self.voice_config.lock().await.vad_max_utterance_sec;
            if started_at.is_some_and(|t| t.elapsed().as_secs_f64() > max_utt) {
                let had_speech = {
                    let g = self.inner.lock().await;
                    g.realtime_speech_detected || !g.realtime_user_transcript.trim().is_empty()
                };
                if !had_speech {
                    {
                        let mut g = self.inner.lock().await;
                        if g.turn_seq == snap_seq {
                            Self::clear_realtime_pending_audio_locked(&g);
                            g.realtime_turn_active = false;
                            g.utterance_finalized = true;
                            g.audio_buffer.clear();
                        }
                    }
                    self.send_station_stt_end("").await;
                    self.return_to_idle().await;
                    self.after_return_to_idle_realtime().await;
                    return;
                }
                warn!("Realtime WS max utterance timeout ({max_utt}s) reached");
                self.fallback_realtime_to_local(
                    "Realtime utterance timeout",
                    snap_seq,
                    false,
                    true,
                )
                .await;
                return;
            }
            if let Some(session) = rt_session {
                if let Err(err) = session.send_pcm16_16k(pcm16_frame.to_vec()) {
                    warn!("Realtime audio send failed: {err}");
                    self.fallback_realtime_to_local(
                        &format!("Realtime WS send error: {err}"),
                        snap_seq,
                        false,
                        false,
                    )
                    .await;
                }
            } else if !rt_connecting && !rt_has_active {
                self.fallback_realtime_to_local(
                    "Realtime session missing",
                    snap_seq,
                    false,
                    false,
                )
                .await;
            }
            return;
        }

        let decision = match self
            .ml
            .vad_frame(&snap_session.to_string(), pcm16_frame)
            .await
        {
            Ok(d) => d,
            Err(err) => {
                warn!("VAD frame error: {err}");
                return;
            }
        };

        // Re-check monotonic turn_seq and session_id after await to drop stale trailing packets.
        enum FrameAction {
            ReturnIdle,
            SubmitPreservedPrefix,
            ResetApprovalVad(Uuid),
            ResetHeldPttVad(Uuid),
            Transcribe {
                raw: Vec<u8>,
                defer_stt_end: bool,
                cont_vad_sid: Option<Uuid>,
            },
        }
        let max_utt_exceeded = started_at
            .is_some_and(|t| t.elapsed().as_secs_f64() > max_utterance_sec)
            || decision.state == VadState::MaxDurationReached;
        let action = {
            let mut g = self.inner.lock().await;
            if g.turn_seq != snap_seq || g.session_id != snap_session || g.utterance_finalized {
                return;
            }
            if decision.state == VadState::Speaking || decision.should_finalize {
                g.local_vad_speech_active = true;
                self.mark_web_live_speech_active(true);
            } else if decision.state == VadState::WaitingSpeech {
                let active =
                    g.local_vad_speech_active || decision.speech_prob >= local_vad_threshold;
                self.mark_web_live_speech_active(active);
            }
            if decision.state == VadState::Speaking && g.state == FsmState::FollowUp {
                Self::cancel_followup_locked(&mut g);
            }
            if g.web_ptt_held && !max_utt_exceeded {
                if !decision.should_finalize {
                    return;
                }
                if decision.state == VadState::NoSpeechTimeout {
                    let sid = Uuid::new_v4();
                    g.session_id = sid;
                    g.session_state.session_id = sid.to_string();
                    FrameAction::ResetHeldPttVad(sid)
                } else {
                    // Suppress Silero VAD silence_end while Web PTT is held; finalize on release.
                    g.web_ptt_deferred_finalize = true;
                    return;
                }
            } else if !decision.should_finalize && !max_utt_exceeded {
                return;
            } else {
                g.utterance_finalized = true;
                g.web_ptt_deferred_finalize = false;

                if decision.state == VadState::NoSpeechTimeout && !max_utt_exceeded {
                    g.audio_buffer.clear();
                    if g.state == FsmState::AwaitingApproval {
                        g.utterance_finalized = false;
                        let sid = Uuid::new_v4();
                        g.session_id = sid;
                        FrameAction::ResetApprovalVad(sid)
                    } else if g.state == FsmState::Listening
                        && g.interrupted_thinking_prefix
                            .as_ref()
                            .is_some_and(|(p, ts, _, _)| {
                                ts.elapsed() <= INTERRUPTED_THINKING_MERGE_MAX_AGE
                                    && !p.trim().is_empty()
                            })
                    {
                        if let Some((_, ts, _, _)) = g.interrupted_thinking_prefix.as_mut() {
                            *ts = Instant::now();
                        }
                        g.response_started_at = Some(Instant::now());
                        self.transition_locked(&mut g, FsmState::Thinking, None);
                        FrameAction::SubmitPreservedPrefix
                    } else {
                        FrameAction::ReturnIdle
                    }
                } else {
                    let raw = std::mem::take(&mut g.audio_buffer);
                    let mut defer_stt_end = false;
                    let mut cont_vad_sid = None;
                    if g.state != FsmState::AwaitingApproval {
                        g.came_from_followup = g.state == FsmState::FollowUp;
                        Self::cancel_followup_locked(&mut g);
                        g.response_started_at = Some(Instant::now());
                        self.transition_locked(&mut g, FsmState::Thinking, None);
                        if g.web_live_tx.is_none() {
                            defer_stt_end = true;
                            g.station_stt_deferred_pending = true;
                            g.station_stt_end_sent = false;
                            g.pending_thinking_audio = Some(raw.clone());
                            let csid = Uuid::new_v4();
                            g.thinking_continuation_vad_session = Some(csid);
                            g.thinking_continuation_buf.clear();
                            self.spawn_thinking_stt_grace_timer_locked(&mut g);
                            cont_vad_sid = Some(csid);
                        }
                    }
                    FrameAction::Transcribe {
                        raw,
                        defer_stt_end,
                        cont_vad_sid,
                    }
                }
            }
        };

        match action {
            FrameAction::ReturnIdle => {
                self.send_station_stt_end("").await;
                self.return_to_idle().await;
                self.after_return_to_idle_realtime().await;
            }
            FrameAction::SubmitPreservedPrefix => {
                info!("NoSpeechTimeout after early-Thinking continuation; submitting preserved prefix");
                self.send_station_stt_end("").await;
                self.handle_transcribed_text("").await;
            }
            FrameAction::ResetApprovalVad(sid) => {
                let _ = self.ml.vad_reset(&sid.to_string()).await;
            }
            FrameAction::ResetHeldPttVad(sid) => {
                let _ = self
                    .ml
                    .vad_reset_with_options(
                        &sid.to_string(),
                        Self::listening_vad_options(&voice_cfg_snapshot),
                    )
                    .await;
            }
            FrameAction::Transcribe {
                raw: raw_audio,
                defer_stt_end,
                cont_vad_sid,
            } => {
                if defer_stt_end {
                    if let Some(csid) = cont_vad_sid {
                        let _ = self
                            .ml
                            .vad_reset_with_options(
                                &csid.to_string(),
                                Self::listening_vad_options(&voice_cfg_snapshot),
                            )
                            .await;
                    }
                } else {
                    self.send_station_stt_end("").await;
                }
                self.spawn_process_recorded_audio(raw_audio, snap_seq).await;
            }
        }
    }

    pub async fn handle_stop(self: &Arc<Self>, abort: bool) {
        let (
            action,
            prev_audio_task,
            prev_tts_task,
            prev_vf_task,
            prev_guard_task,
            rt_clip_to_abort,
            rt_ann_to_abort,
            keep_rt_warm,
            detached_rt,
            stop_epoch,
            interrupt_target,
        ) = {
            let mut g = self.inner.lock().await;
            let valid_state = matches!(
                g.state,
                FsmState::Listening | FsmState::FollowUp | FsmState::AwaitingApproval
            ) || (abort && g.state == FsmState::Thinking);
            if !valid_state {
                if !abort && g.state == FsmState::Thinking && g.station_stt_deferred_pending {
                    drop(g);
                    self.flush_deferred_station_stt_end().await;
                }
                return;
            }
            if abort {
                let prev_task = g.process_audio_task.take();
                let prev_tts = g.tts_worker_task.take();
                let is_awaiting_approval = g.state == FsmState::AwaitingApproval;
                let prev_vf = if is_awaiting_approval {
                    None
                } else {
                    g.voice_front_task.take()
                };
                let prev_guard = if is_awaiting_approval {
                    None
                } else {
                    g.turn_guard_task.take()
                };
                let clip_to_abort = g.active_clip_id.take();
                let ann_to_abort = g.announce_task.take();
                // Abort background tasks synchronously before closing phrase_tx so a cancelled
                // VoiceFront turn can never fire delegate_to_brain / control_active_work / media tools.
                for handle in [&prev_guard, &prev_vf, &prev_task, &prev_tts, &ann_to_abort]
                    .into_iter()
                    .flatten()
                {
                    if !is_current_task(handle) {
                        handle.abort();
                    }
                }
                if let Some(tx) = g.phrase_tx.take() {
                    let _ = tx.send(None);
                }
                if !is_awaiting_approval {
                    if let Some(waiter) = g.web_reply_waiter.take() {
                        let _ = waiter.send(Err("interrupted".to_string()));
                    }
                    if let Some(done_tx) = g.web_playback_done_tx.take() {
                        let _ = done_tx.send(false);
                    }
                }
                let has_active_rt = Self::has_active_realtime_locked(&g);
                let has_connect_task = g
                    .realtime_connect_task
                    .as_ref()
                    .is_some_and(|h| !h.is_finished());
                let has_reconnect_task = g
                    .realtime_reconnect_task
                    .as_ref()
                    .is_some_and(|h| !h.is_finished());
                let was_delegation_in_flight = g.realtime_delegation_in_flight;
                let rt_involved = has_active_rt
                    || g.realtime_connecting
                    || has_connect_task
                    || has_reconnect_task
                    || g.realtime_turn_active
                    || was_delegation_in_flight;
                let hard_reset = !is_awaiting_approval
                    && rt_involved
                    && (g.realtime_audio_frames > 0
                        || !g.realtime_pending_audio.is_empty()
                        || has_connect_task
                        || g.realtime_connecting
                        || was_delegation_in_flight);
                let (turn_id, was_opencode_turn) = if is_awaiting_approval {
                    (None, false)
                } else {
                    (
                        g.active_turn_id.take(),
                        g.active_opencode_turn_epoch.take().is_some(),
                    )
                };
                let interrupt_target = if (hard_reset && was_delegation_in_flight)
                    || (g.state == FsmState::Thinking && turn_id.is_some())
                {
                    g.voice_thread_id
                        .clone()
                        .map(|tid| (tid, turn_id.clone()))
                } else {
                    None
                };
                if !is_awaiting_approval {
                    if was_opencode_turn {
                        g.retire_aborted_opencode_turn_ids(turn_id.as_deref());
                    } else {
                        g.active_opencode_seen_ids.clear();
                    }
                }
                let keep_warm = !hard_reset && (has_active_rt || g.realtime_connecting);
                let had_rt_turn = g.realtime_response_started || g.realtime_turn_active;
                // Strictly BEFORE releasing the lock: on hard_reset atomically detach all
                // realtime handles & bump realtime_session_gen so any queued Closed/Error
                // event in the old event_task exits immediately without touching turn_seq,
                // realtime_status, or scheduling a duplicate reconnect.
                Self::clear_realtime_pending_audio_locked(&g);
                g.realtime_local_fallback_active = false;
                let detached_rt = if hard_reset {
                    g.realtime_reconnect_attempts = 0;
                    Some(Self::detach_realtime_locked(&mut g, true, true))
                } else {
                    g.realtime_turn_active = false;
                    g.realtime_response_started = false;
                    g.realtime_speech_detected = false;
                    g.realtime_last_speech_at = None;
                    g.realtime_transcript_activity_at = None;
                    g.realtime_user_transcript_done = false;
                    g.realtime_speech_gate.reset();
                    g.realtime_audio_frames = 0;
                    g.realtime_raw_peak = 0;
                    g.realtime_user_transcript.clear();
                    g.realtime_user_recorded = false;
                    g.realtime_local_cmd_handled = false;
                    g.realtime_delegation_in_flight = false;
                    g.realtime_active_delegation_ids.clear();
                    g.realtime_delegation_started_at = None;
                    g.realtime_delegation_completed_at = None;
                    g.realtime_turn_delegated = false;
                    g.realtime_proactive_allowed_until = None;
                    g.realtime_filler_turn = false;
                    g.current_turn_delegation_ms = None;
                    g.realtime_pending_audio.clear();
                    g.realtime_suppress_until_turn_done = false;
                    g.realtime_stale_response_in_flight = false;
                    if had_rt_turn && has_active_rt {
                        if let Some(sess) = &g.realtime_session {
                            let _ = sess.send_response_cancel();
                        }
                        g.realtime_ignore_audio_until = Some(
                            Instant::now()
                                + Duration::from_millis(REALTIME_TRAILING_AUDIO_SUPPRESS_MS),
                        );
                    }
                    Self::cancel_realtime_watchdog_locked(&mut g);
                    None
                };
                g.audio_buffer.clear();
                if is_awaiting_approval {
                    g.utterance_finalized = false;
                    (
                        StopAction::Noop,
                        prev_task,
                        prev_tts,
                        prev_vf,
                        prev_guard,
                        clip_to_abort,
                        ann_to_abort,
                        keep_warm,
                        None,
                        g.turn_seq,
                        None,
                    )
                } else {
                    let epoch = self.bump_turn_seq_locked(&mut g);
                    g.utterance_finalized = true;
                    (
                        StopAction::Idle,
                        prev_task,
                        prev_tts,
                        prev_vf,
                        prev_guard,
                        clip_to_abort,
                        ann_to_abort,
                        keep_warm,
                        detached_rt,
                        epoch,
                        interrupt_target,
                    )
                }
            } else if g.realtime_turn_active {
                let should_arm = !g.realtime_response_started;
                drop(g);
                if should_arm {
                    self.arm_realtime_watchdog(true).await;
                }
                return;
            } else if g.utterance_finalized {
                // Guard against late audio.end after VAD already finalized.
                return;
            } else {
                g.utterance_finalized = true;
                let raw = std::mem::take(&mut g.audio_buffer);
                if raw.len() >= 3200 {
                    if g.state != FsmState::AwaitingApproval {
                        g.came_from_followup = g.state == FsmState::FollowUp;
                        Self::cancel_followup_locked(&mut g);
                        g.response_started_at = Some(Instant::now());
                        self.transition_locked(&mut g, FsmState::Thinking, None);
                    }
                    (
                        StopAction::Transcribe(raw, g.turn_seq),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        false,
                        None,
                        g.turn_seq,
                        None,
                    )
                } else if g.state == FsmState::AwaitingApproval {
                    g.utterance_finalized = false;
                    (
                        StopAction::ReopenApprovalMic,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        false,
                        None,
                        g.turn_seq,
                        None,
                    )
                } else {
                    (
                        StopAction::Idle,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        false,
                        None,
                        g.turn_seq,
                        None,
                    )
                }
            }
        };

        abort_and_await_if_not_current(prev_guard_task).await;
        abort_and_await_if_not_current(prev_vf_task).await;
        abort_join_handle_if_not_current(prev_audio_task);
        abort_join_handle_if_not_current(prev_tts_task);
        abort_join_handle_if_not_current(rt_ann_to_abort);
        if let Some(cid) = rt_clip_to_abort {
            self.publish_stream_abort(&cid).await;
        }

        match action {
            StopAction::Noop => {}
            StopAction::ReopenApprovalMic => {
                self.reopen_approval_mic_if_station().await;
            }
            StopAction::Idle => {
                if let Some(detached) = detached_rt {
                    self.finish_detached_realtime_shutdown(detached, None, true)
                        .await;
                    if let Some((tid, _turn_id)) = interrupt_target {
                        if self.opencode.is_connected() {
                            if let Err(err) = self.opencode.interrupt_session(&tid).await {
                                warn!(
                                    "Failed to interrupt delegated OpenCode turn on realtime abort: {err}"
                                );
                            }
                        }
                    }
                    if self.inner.lock().await.turn_seq == stop_epoch {
                        self.return_to_idle().await;
                        self.maybe_schedule_realtime_reconnect().await;
                    }
                } else {
                    if let Some((tid, _turn_id)) = interrupt_target {
                        if self.opencode.is_connected() {
                            if let Err(err) = self.opencode.interrupt_session(&tid).await {
                                warn!("Failed to interrupt OpenCode turn on voice stop abort: {err}");
                            }
                        }
                    }
                    if self.inner.lock().await.turn_seq == stop_epoch {
                        self.return_to_idle().await;
                        if keep_rt_warm && self.is_realtime_active().await {
                            self.after_return_to_idle_realtime().await;
                        } else if keep_rt_warm {
                            self.schedule_realtime_idle_teardown().await;
                        } else {
                            self.after_return_to_idle_realtime().await;
                        }
                    }
                }
            }
            StopAction::Transcribe(raw_audio, expected_seq) => {
                self.send_station_stt_end("").await;
                self.spawn_process_recorded_audio(raw_audio, expected_seq)
                    .await;
            }
        }
    }

    async fn spawn_process_recorded_audio(self: &Arc<Self>, raw_audio: Vec<u8>, expected_seq: u64) {
        let prev = {
            let mut g = self.inner.lock().await;
            if g.turn_seq != expected_seq {
                return;
            }
            let this = Arc::clone(self);
            let handle = tokio::spawn(async move {
                this.process_recorded_audio(&raw_audio, expected_seq).await;
            });
            g.process_audio_task.replace(handle)
        };
        abort_join_handle_if_not_current(prev);
    }

    async fn process_recorded_audio(self: &Arc<Self>, pcm16: &[u8], expected_seq: u64) {
        let duration_ms = (pcm16.len() / 32) as u32;
        let rms = pcm16_rms(pcm16);
        {
            let mut g = self.inner.lock().await;
            if g.turn_seq == expected_seq {
                g.last_audio_duration_ms = duration_ms;
                g.last_audio_rms = rms;
            }
        }
        let stt_audio = trim_pcm16_silence(pcm16);
        let stt_res = match self.ml.stt_transcribe(stt_audio, 16000).await {
            Ok(r) => r,
            Err(err) => {
                warn!("STT transcribe error: {err}");
                let (still_current, is_awaiting) = {
                    let g = self.inner.lock().await;
                    if g.turn_seq != expected_seq {
                        (false, false)
                    } else if g.state == FsmState::AwaitingApproval {
                        (false, true)
                    } else {
                        (true, false)
                    }
                };
                if is_awaiting {
                    self.reopen_approval_mic_if_station().await;
                } else if still_current {
                    self.return_to_idle().await;
                    self.after_return_to_idle_realtime().await;
                }
                return;
            }
        };
        {
            let mut g = self.inner.lock().await;
            if g.turn_seq != expected_seq {
                return;
            }
            g.pending_stt_ms = (!stt_res.text.trim().is_empty()).then_some(stt_res.latency_ms);
        }
        self.handle_transcribed_text(&stt_res.text).await;
    }

    async fn reopen_followup_mic_silent_wav(&self) {
        let sr = self.ml.tts_sample_rate();
        let silent_samples = ((sr as f64) * 0.05) as usize;
        let silent_pcm = vec![0u8; silent_samples * 2];
        let (clip_id, url) = self
            .audio_publisher
            .create_static_wav_clip(&silent_pcm, sr);
        self.station.set_wake_sound(false).await;
        let _ = self
            .station
            .announce(&url, "", true, Duration::from_secs(60))
            .await;
        let mut g = self.inner.lock().await;
        if g.active_clip_id.as_deref() == Some(clip_id.as_str()) {
            g.active_clip_id = None;
        }
    }

    fn is_approval_still_pending(&self, aid: &str) -> bool {
        match self.state_store.get_approval(aid) {
            Some(rec) => rec.status == "pending",
            None => true,
        }
    }

    async fn close_orphaned_station_mic_if_idle(&self) {
        let should_close = {
            let g = self.inner.lock().await;
            g.state == FsmState::Idle && Self::current_web_live_target_locked(&g).is_none()
        };
        if should_close {
            self.set_ducking(false).await;
            self.station.send_run_end().await;
            self.station.set_wake_sound(true).await;
        }
    }

    async fn reopen_approval_mic_if_station(&self) {
        let (should_reopen, reset_sid) = {
            let mut g = self.inner.lock().await;
            if g.state != FsmState::AwaitingApproval {
                (false, None)
            } else {
                let still_pending = g
                    .active_approval_id
                    .as_deref()
                    .is_none_or(|aid| self.is_approval_still_pending(aid));
                if !still_pending {
                    (false, None)
                } else {
                    g.utterance_finalized = false;
                    g.audio_buffer.clear();
                    let sid = Uuid::new_v4();
                    g.session_id = sid;
                    let is_station = g
                        .bg_approval_target
                        .unwrap_or(g.last_user_audio_target)
                        == ResponseAudioTarget::Station
                        && Self::current_web_live_target_locked(&g).is_none();
                    (is_station, Some(sid))
                }
            }
        };
        if let Some(sid) = reset_sid {
            let _ = self.ml.vad_reset(&sid.to_string()).await;
        }
        if should_reopen {
            self.reopen_followup_mic_silent_wav().await;
            self.close_orphaned_station_mic_if_idle().await;
        }
    }

    fn spawn_followup_timeout_locked(
        self: &Arc<Self>,
        g: &mut FsmInner,
        timeout_sec: f32,
        log_label: &'static str,
    ) {
        Self::cancel_followup_locked(g);
        let ep = g.turn_seq;
        let this = Arc::clone(self);
        let timeout = Duration::from_secs_f32(timeout_sec.max(0.05));
        g.followup_task = Some(tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            let should_timeout = {
                let g2 = this.inner.lock().await;
                g2.state == FsmState::FollowUp && g2.turn_seq == ep
            };
            if should_timeout {
                info!("{log_label} ({timeout_sec:.1}s); returning to IDLE.");
                this.return_to_idle_with_reason(Some(CloseReason::SilenceTimeout))
                    .await;
                this.after_return_to_idle_realtime().await;
            }
        }));
    }

    async fn handle_tier2_noise_rejection(self: &Arc<Self>) -> bool {
        let recycle_stale = {
            let mut g = self.inner.lock().await;
            if g.came_from_followup
                && g.realtime_local_fallback_active
                && g.realtime_stale_response_in_flight
                && Self::has_active_realtime_locked(&g)
            {
                g.realtime_stale_response_in_flight = false;
                true
            } else {
                false
            }
        };
        if recycle_stale {
            warn!(
                "Recycling Realtime WS session on Tier 2 rejection after stale response overlapped local fallback"
            );
            self.shutdown_realtime_inner(None, true, true, false).await;
            self.inner.lock().await.realtime_reconnect_pending = true;
        }

        let voice_cfg = self.voice_config.lock().await.clone();
        let (
            came_from_followup,
            should_retry,
            skip_vad_reset,
            should_schedule_reconnect,
            rem_window,
            new_sid,
            vad_opts,
        ) = {
            let mut g = self.inner.lock().await;
            if !g.came_from_followup {
                (
                    false,
                    false,
                    false,
                    false,
                    0.0,
                    Uuid::nil(),
                    VadResetOptions::default(),
                )
            } else {
                g.session_state.consecutive_rejected += 1;
                let rem = g
                    .followup_started_at
                    .map(|s| (g.followup_window_sec - s.elapsed().as_secs_f32()).max(0.0))
                    .unwrap_or(0.0);
                if g.session_state.consecutive_rejected == 1 && rem > 2.5 {
                    let was_local_fallback = g.realtime_local_fallback_active;
                    g.came_from_followup = false;
                    g.realtime_local_fallback_active = false;
                    if was_local_fallback {
                        Self::refresh_post_fallback_suppression_locked(&mut g, Instant::now());
                    }
                    Self::clear_realtime_pending_audio_locked(&g);
                    let has_alive_rt = Self::has_active_realtime_locked(&g);
                    let sched_reconnect = !has_alive_rt && g.realtime_reconnect_pending;
                    if sched_reconnect {
                        g.realtime_reconnect_pending = false;
                    }
                    g.realtime_turn_active = has_alive_rt;
                    g.realtime_response_started = false;
                    g.realtime_speech_detected = false;
                    g.realtime_last_speech_at = None;
                    g.realtime_transcript_activity_at = None;
                    g.realtime_user_transcript_done = false;
                    g.realtime_speech_gate.reset();
                    Self::cancel_realtime_watchdog_locked(&mut g);
                    g.realtime_user_transcript.clear();
                    g.realtime_user_recorded = false;
                    g.audio_buffer.clear();
                    g.utterance_finalized = false;
                    let sid = Uuid::new_v4();
                    g.session_id = sid;
                    g.session_state.session_id = sid.to_string();
                    self.transition_locked(&mut g, FsmState::FollowUp, None);
                    self.spawn_followup_timeout_locked(
                        &mut g,
                        rem,
                        "Follow-up window timed out after noise rejection",
                    );
                    let opts = Self::follow_up_vad_options(&g.policy, &voice_cfg, rem);
                    self.sync_dialogue_metrics_locked(&g);
                    (true, true, has_alive_rt, sched_reconnect, rem, sid, opts)
                } else {
                    Self::clear_realtime_pending_audio_locked(&g);
                    (
                        true,
                        false,
                        false,
                        false,
                        rem,
                        Uuid::nil(),
                        VadResetOptions::default(),
                    )
                }
            }
        };
        if !came_from_followup {
            return false;
        }
        if should_retry {
            info!(
                "Tier 2 rejected noise/filler in FollowUp; staying in FollowUp ({rem_window:.1}s left)"
            );
            self.flush_deferred_station_stt_end().await;
            self.state_store
                .update_station(|s| s.led_state = "listening".to_string());
            if !skip_vad_reset {
                let _ = self
                    .ml
                    .vad_reset_with_options(&new_sid.to_string(), vad_opts)
                    .await;
            }
            if should_schedule_reconnect {
                self.maybe_schedule_realtime_reconnect().await;
            }
            self.reopen_followup_mic_silent_wav().await;
        } else {
            info!("Tier 2 rejected noise/filler in FollowUp; closing dialogue silently.");
            self.return_to_idle_with_reason(Some(CloseReason::NoiseRejected))
                .await;
            self.after_return_to_idle_realtime().await;
        }
        true
    }

    pub async fn handle_transcribed_text(self: &Arc<Self>, text: &str) {
        let raw_cleaned = text.trim();
        let fresh_prefix = {
            let mut g = self.inner.lock().await;
            g.pending_thinking_audio = None;
            g.interrupted_thinking_prefix
                .take()
                .and_then(|(p, ts, msg_id, can_reuse_db_id)| {
                    (ts.elapsed() <= INTERRUPTED_THINKING_MERGE_MAX_AGE && !p.trim().is_empty())
                        .then_some((p, msg_id, can_reuse_db_id))
                })
        };

        let (merged_text, transcript_id, can_reuse_db_id) = match fresh_prefix {
            Some((prefix, prev_id, can_reuse)) => {
                let merged = Self::merge_interrupted_prefix(&prefix, raw_cleaned);
                info!(
                    prefix_chars = prefix.chars().count(),
                    continuation_chars = raw_cleaned.chars().count(),
                    merged_chars = merged.chars().count(),
                    "Merged interrupted early-Thinking utterance with continued speech"
                );
                (merged, prev_id, can_reuse)
            }
            None => (raw_cleaned.to_string(), None, false),
        };
        let cleaned = merged_text.as_str();
        if cleaned.is_empty() {
            if self.handle_tier2_noise_rejection().await {
                return;
            }
            let is_awaiting = self.inner.lock().await.state == FsmState::AwaitingApproval;
            if is_awaiting {
                self.reopen_approval_mic_if_station().await;
            } else {
                Self::clear_realtime_pending_audio_locked(&*self.inner.lock().await);
                self.return_to_idle_with_reason(Some(CloseReason::NoiseRejected))
                    .await;
                self.after_return_to_idle_realtime().await;
            }
            return;
        }

        // 1. Approval confirmation path (checked before Tier 2/3 so explicit approval/denial phrases resolve approvals)
        let approval_id = {
            let g = self.inner.lock().await;
            if g.state == FsmState::AwaitingApproval {
                g.active_approval_id.clone()
            } else {
                None
            }
        };
        if let Some(aid) = approval_id {
            let msg_id = crate::state::new_message_id();
            let now_ms = chrono::Utc::now().timestamp_millis();
            self.state_store.add_transcript_with_meta(
                Some(msg_id.clone()),
                Some(now_ms),
                "user",
                cleaned,
                None,
            );
            self.record_non_dialogue_message_with_meta(
                Some(msg_id),
                Some(now_ms),
                "user",
                "approval",
                "voice_local",
                cleaned,
                None,
            )
            .await;
            match classify_approval_utterance(cleaned) {
                Some(approved) => {
                    self.state_store
                        .resolve_approval(&aid, approved, "voice", false);
                }
                None => {
                    info!(
                        "Unrecognized utterance '{}' while AwaitingApproval; keeping approval pending",
                        cleaned
                    );
                    self.reopen_approval_mic_if_station().await;
                }
            }
            return;
        }

        // Tier 2 & Tier 3 classification
        let (came_from_followup, ultrashort_low_rms, classification, closing_ack_mode) = {
            let g = self.inner.lock().await;
            let ultrashort =
                g.came_from_followup && g.last_audio_duration_ms > 0 && g.last_audio_duration_ms < 300 && g.last_audio_rms < 0.015;
            let cls = g.policy.classify_user_utterance(
                cleaned,
                g.session_state.last_assistant_act,
                g.came_from_followup,
                g.session_state.turn_count,
            );
            (g.came_from_followup, ultrashort, cls, g.policy.closing_ack_mode)
        };

        if came_from_followup && (ultrashort_low_rms || classification.is_noise_or_filler) {
            let _ = self.handle_tier2_noise_rejection().await;
            return;
        }

        let user_now_ms = chrono::Utc::now().timestamp_millis();
        let user_msg_id = match (transcript_id, can_reuse_db_id) {
            (Some(prev_id), true) => {
                if !self.state_store.update_transcript_text(&prev_id, cleaned) {
                    self.state_store.add_transcript_with_meta(
                        Some(prev_id.clone()),
                        Some(user_now_ms),
                        "user",
                        cleaned,
                        None,
                    );
                }
                prev_id
            }
            (Some(prev_id), false) => {
                let fresh_id = crate::state::new_message_id();
                if !self.state_store.update_transcript_text(&prev_id, cleaned) {
                    self.state_store.add_transcript_with_meta(
                        Some(fresh_id.clone()),
                        Some(user_now_ms),
                        "user",
                        cleaned,
                        None,
                    );
                }
                fresh_id
            }
            (None, _) => {
                let id = crate::state::new_message_id();
                self.state_store.add_transcript_with_meta(
                    Some(id.clone()),
                    Some(user_now_ms),
                    "user",
                    cleaned,
                    None,
                );
                id
            }
        };

        // Tier 3: Fast-Path Closing Intent Engine before OpenCode
        if classification.is_closing {
            self.flush_deferred_station_stt_end().await;
            let close_reason = if classification.act == UserDialogueAct::ClosingExplicit {
                CloseReason::ExplicitClosing
            } else {
                CloseReason::SoftClosing
            };
            self.record_non_dialogue_message_with_meta(
                Some(user_msg_id),
                Some(user_now_ms),
                "user",
                "closing",
                "voice_local",
                cleaned,
                None,
            )
            .await;
            Self::clear_realtime_pending_audio_locked(&*self.inner.lock().await);
            if classification.is_immediate_stop || closing_ack_mode == ClosingAckMode::Silent {
                info!("Tier 3 silent close on '{cleaned}'");
                self.return_to_idle_with_reason(Some(close_reason)).await;
                self.after_return_to_idle_realtime().await;
                return;
            }
            let ack = classification
                .closing_ack_phrase
                .as_deref()
                .unwrap_or("Пожалуйста!");
            info!("Tier 3 brief closing ack '{ack}' on '{cleaned}'");
            self.record_non_dialogue_message("assistant", "closing_ack", "voice_local", ack, None)
                .await;
            let ack_target = self.inner.lock().await.turn_audio_target;
            let _ = self.speak_one_shot_for_target(ack, false, ack_target).await;
            self.return_to_idle_with_reason(Some(close_reason)).await;
            self.after_return_to_idle_realtime().await;
            return;
        }

        // 2. Local media command interception BEFORE calling OpenCode
        if let Some(local_cmd) = match_local_command(cleaned) {
            self.flush_deferred_station_stt_end().await;
            info!(
                "Intercepted local media command: {} ({:?})",
                local_cmd.action, local_cmd.value
            );
            self.record_non_dialogue_message_with_meta(
                Some(user_msg_id),
                Some(user_now_ms),
                "user",
                "local_command",
                "voice_local",
                cleaned,
                None,
            )
            .await;
            if let Some(cb) = &self.on_local_media_command {
                let _ = cb(local_cmd.clone()).await;
            }
            if let Some(earcon_cb) = &self.on_earcon {
                earcon_cb(local_cmd.earcon.clone()).await;
            }
            let sys_note = format!("Локальная команда медиа: {}", local_cmd.action);
            let sys_id = crate::state::new_message_id();
            let sys_ms = chrono::Utc::now().timestamp_millis();
            self.state_store.add_transcript_with_meta(
                Some(sys_id.clone()),
                Some(sys_ms),
                "system",
                sys_note.clone(),
                None,
            );
            self.record_non_dialogue_message_with_meta(
                Some(sys_id),
                Some(sys_ms),
                "system",
                "local_command",
                "voice_local",
                &sys_note,
                None,
            )
            .await;
            let recycle_stale = {
                let mut g = self.inner.lock().await;
                Self::clear_realtime_pending_audio_locked(&g);
                if g.realtime_local_fallback_active
                    && g.realtime_stale_response_in_flight
                    && Self::has_active_realtime_locked(&g)
                {
                    g.realtime_stale_response_in_flight = false;
                    true
                } else {
                    false
                }
            };
            if recycle_stale {
                warn!(
                    "Recycling Realtime WS session on local media command after stale response overlapped local fallback"
                );
                self.shutdown_realtime_inner(None, true, true, false).await;
                self.inner.lock().await.realtime_reconnect_pending = true;
            }
            let voice_cfg = self.voice_config.lock().await.clone();
            let (keep_short_window, skip_vad_reset, should_schedule_reconnect, new_sid, vad_opts) = {
                let mut g = self.inner.lock().await;
                g.session_state.turn_count += 1;
                g.session_state.consecutive_rejected = 0;
                g.current_is_local_command = true;
                g.came_from_followup = false;
                let is_stop_or_pause = matches!(local_cmd.action.as_str(), "stop" | "pause");
                if g.session_state.turn_count > 1
                    && !is_stop_or_pause
                    && g.policy.mode == DialogueMode::Continuous
                {
                    let win = g.policy.follow_up_min_sec.max(3.0);
                    g.audio_buffer.clear();
                    g.utterance_finalized = false;
                    let sid = Uuid::new_v4();
                    g.session_id = sid;
                    g.session_state.session_id = sid.to_string();
                    let was_local_fallback = g.realtime_local_fallback_active;
                    let has_alive_rt = Self::has_active_realtime_locked(&g);
                    let sched_reconnect = !has_alive_rt && g.realtime_reconnect_pending;
                    if sched_reconnect {
                        g.realtime_reconnect_pending = false;
                    }
                    g.realtime_local_fallback_active = false;
                    if was_local_fallback {
                        Self::refresh_post_fallback_suppression_locked(&mut g, Instant::now());
                    }
                    g.realtime_turn_active = has_alive_rt;
                    g.realtime_response_started = false;
                    g.realtime_speech_detected = false;
                    g.realtime_last_speech_at = None;
                    g.realtime_transcript_activity_at = None;
                    g.realtime_user_transcript_done = false;
                    g.realtime_speech_gate.reset();
                    g.followup_started_at = Some(Instant::now());
                    g.followup_window_sec = win;
                    g.session_state.last_window_sec = win;
                    self.transition_locked(&mut g, FsmState::FollowUp, None);
                    self.spawn_followup_timeout_locked(
                        &mut g,
                        win,
                        "Mid-dialogue local command follow-up window timed out",
                    );
                    let opts = Self::follow_up_vad_options(&g.policy, &voice_cfg, win);
                    self.sync_dialogue_metrics_locked(&g);
                    (true, has_alive_rt, sched_reconnect, sid, opts)
                } else {
                    (false, false, false, Uuid::nil(), VadResetOptions::default())
                }
            };
            if keep_short_window {
                self.state_store
                    .update_station(|s| s.led_state = "listening".to_string());
                if !skip_vad_reset {
                    let _ = self
                        .ml
                        .vad_reset_with_options(&new_sid.to_string(), vad_opts)
                        .await;
                }
                if should_schedule_reconnect {
                    self.maybe_schedule_realtime_reconnect().await;
                }
                self.reopen_followup_mic_silent_wav().await;
            } else {
                self.return_to_idle_with_reason(Some(CloseReason::LocalCommandOneShot))
                    .await;
                self.after_return_to_idle_realtime().await;
            }
            return;
        }

        {
            let mut g = self.inner.lock().await;
            g.current_turn_channel = "voice_local";
            g.current_turn_user_text = Some(cleaned.to_string());
            g.current_turn_user_msg_id = Some(user_msg_id.clone());
            g.pending_user_msg = Some((user_msg_id, user_now_ms));
            g.session_state.turn_count += 1;
            g.session_state.consecutive_rejected = 0;
            g.session_state.last_user_act = Some(classification.act);
            g.current_user_act = classification.act;
            g.current_is_local_command = false;
            g.came_from_followup = false;
            self.sync_dialogue_metrics_locked(&g);
        }

        // 3. Interactive OpenCode turn
        self.start_opencode_turn(cleaned).await;
    }

    /// Submit a text message from the web/mobile chat UI.
    /// When `speak == false` (default), the response streams to the chat UI without
    /// triggering Station 2 TTS audio playback or reopening the station microphone.
    pub async fn handle_text_message(
        self: &Arc<Self>,
        text: &str,
        speak: bool,
    ) -> Result<(), String> {
        self.handle_text_message_with_channel(text, speak, "web_chat")
            .await
    }

    async fn handle_text_message_with_channel(
        self: &Arc<Self>,
        text: &str,
        speak: bool,
        channel: &'static str,
    ) -> Result<(), String> {
        let cleaned = text.trim();
        if cleaned.is_empty() {
            return Err("empty_message".to_string());
        }

        // If a previous response is still running, cleanly interrupt it before starting a new turn.
        let need_abort = {
            let g = self.inner.lock().await;
            matches!(g.state, FsmState::Thinking | FsmState::Speaking | FsmState::FollowUp)
        };
        if need_abort {
            self.abort_active_response(true, true).await;
        }

        let user_msg_id = crate::state::new_message_id();
        let user_now_ms = chrono::Utc::now().timestamp_millis();
        self.state_store.add_transcript_with_meta(
            Some(user_msg_id.clone()),
            Some(user_now_ms),
            "user",
            cleaned,
            None,
        );

        // Support quick local media commands typed in chat too (e.g. "пауза", "тише")
        if let Some(local_cmd) = match_local_command(cleaned) {
            info!(
                "Intercepted local media command from text chat: {} ({:?})",
                local_cmd.action, local_cmd.value
            );
            self.record_non_dialogue_message_with_meta(
                Some(user_msg_id),
                Some(user_now_ms),
                "user",
                "local_command",
                channel,
                cleaned,
                None,
            )
            .await;
            if let Some(cb) = &self.on_local_media_command {
                let _ = cb(local_cmd.clone()).await;
            }
            let sys_note = format!("Локальная команда медиа: {}", local_cmd.action);
            let sys_id = crate::state::new_message_id();
            let sys_ms = chrono::Utc::now().timestamp_millis();
            self.state_store.add_transcript_with_meta(
                Some(sys_id.clone()),
                Some(sys_ms),
                "system",
                sys_note.clone(),
                None,
            );
            self.record_non_dialogue_message_with_meta(
                Some(sys_id),
                Some(sys_ms),
                "system",
                "local_command",
                channel,
                &sys_note,
                None,
            )
            .await;
            return Ok(());
        }

        {
            let mut g = self.inner.lock().await;
            let target = if speak {
                Self::current_web_live_target_locked(&g).unwrap_or(ResponseAudioTarget::Station)
            } else {
                ResponseAudioTarget::None
            };
            g.current_turn_channel = channel;
            g.current_turn_user_msg_id = Some(user_msg_id.clone());
            g.pending_user_msg = Some((user_msg_id, user_now_ms));
            g.pending_delegation_user = None;
            Self::cancel_thinking_stt_grace_locked(&mut g);
            g.station_stt_deferred_pending = false;
            g.station_stt_end_sent = true;
            g.interrupted_thinking_prefix = None;
            g.pending_thinking_audio = None;
            g.deferred_db_user_msg = None;
            g.turn_audio_target = target;
            g.last_user_audio_target = target;
            g.session_state.turn_count += 1;
            g.session_state.consecutive_rejected = 0;
            g.current_is_local_command = false;
            g.came_from_followup = false;
            g.pending_stt_ms = None;
            g.utterance_started_at = Some(Instant::now());
            g.response_started_at = Some(Instant::now());
            self.sync_dialogue_metrics_locked(&g);
        }

        self.start_opencode_turn_with_speak(cleaned, speak).await;
        Ok(())
    }

    /// Transcribe 16 kHz mono PCM16 audio received from the Web UI (Push-to-Talk)
    /// using the configured `ml-worker` STT engine without touching Station 2.
    pub async fn transcribe_web_audio(
        &self,
        pcm16: &[u8],
        sample_rate: u32,
    ) -> anyhow::Result<String> {
        let res = self.ml.stt_transcribe(pcm16, sample_rate).await?;
        Ok(res.text.trim().to_string())
    }

    /// Synthesize speech for playback in the Web UI browser (never routed to Station 2).
    pub async fn synthesize_web_tts(&self, text: &str) -> anyhow::Result<crate::ml_client::TtsAudio> {
        let mode = self.tts_normalization_mode().await;
        let prepared = if mode.normalizes_tts() {
            crate::dialogue::tts_normalizer::normalize_for_tts(text)
        } else {
            text.trim().to_string()
        };
        let spoken = prepared.trim();
        if spoken.is_empty() {
            return Err(anyhow::anyhow!("empty_tts_text"));
        }
        // Cap single-clip synthesis length so very long code-heavy replies stay snappy.
        let capped: String = spoken.chars().take(1800).collect();
        let mut tts_audio = self.ml.tts_synthesize(&capped).await?;
        self.apply_local_tts_output_gain(&mut tts_audio).await;
        self.state_store
            .record_tts_chunk_latency(tts_audio.latency_ms);
        info!(
            chunk_ms = format_args!("{:.1}", tts_audio.latency_ms),
            bytes = tts_audio.pcm16.len(),
            chars = capped.chars().count(),
            engine = %tts_audio.engine,
            "Web TTS synthesized"
        );
        Ok(tts_audio)
    }

    /// Submit a Push-to-Talk message from the Web UI into the active OpenCode dialogue session
    /// and wait for the final assistant reply text. Station 2 stays completely silent.
    pub async fn handle_web_voice_message(
        self: &Arc<Self>,
        text: &str,
    ) -> Result<String, String> {
        let cleaned = text.trim();
        if cleaned.is_empty() {
            return Err("empty_message".to_string());
        }

        // Handle quick local media commands immediately without waiting on OpenCode.
        if match_local_command(cleaned).is_some() {
            self.handle_text_message_with_channel(cleaned, false, "web_ptt")
                .await?;
            return Ok("Выполнено.".to_string());
        }

        // Interrupt any in-flight turn BEFORE installing our waiter so abort_active_response
        // does not immediately cancel the new waiter.
        let need_abort = {
            let g = self.inner.lock().await;
            matches!(g.state, FsmState::Thinking | FsmState::Speaking | FsmState::FollowUp)
        };
        if need_abort {
            self.abort_active_response(true, true).await;
        }

        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let mut g = self.inner.lock().await;
            if let Some(prev) = g.web_reply_waiter.take() {
                let _ = prev.send(Err("superseded".to_string()));
            }
            g.web_reply_waiter = Some(tx);
        }

        if let Err(err) = self
            .handle_text_message_with_channel(cleaned, false, "web_ptt")
            .await
        {
            let mut g = self.inner.lock().await;
            g.web_reply_waiter = None;
            return Err(err);
        }

        match tokio::time::timeout(Duration::from_secs(120), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("cancelled".to_string()),
            Err(_) => {
                let mut g = self.inner.lock().await;
                g.web_reply_waiter = None;
                Err("timeout".to_string())
            }
        }
    }

    async fn start_opencode_turn(self: &Arc<Self>, user_text: &str) {
        self.start_opencode_turn_with_speak(user_text, true).await;
    }

    async fn start_opencode_turn_with_speak(self: &Arc<Self>, user_text: &str, speak: bool) {
        if let Some(vf) = self.active_voice_front() {
            self.start_voice_front_turn_with_speak(vf, user_text, speak)
                .await;
            return;
        }
        let (norm_tts, chunker_cfg) = {
            let vc = self.voice_config.lock().await;
            (vc.tts_normalization.normalizes_tts(), vc.tts_chunker)
        };
        let (epoch, phrase_rx) = {
            let mut g = self.inner.lock().await;
            Self::cancel_voice_thread_maintenance_locked(&mut g);
            let epoch = self.bump_turn_seq_locked(&mut g);
            g.turn_completed = false;
            g.active_opencode_turn_epoch = Some(epoch);
            g.active_opencode_seen_ids.clear();
            g.current_turn_speak = speak;
            if Self::has_active_realtime_locked(&g) {
                g.realtime_local_fallback_active = true;
            }
            self.transition_locked(&mut g, FsmState::Thinking, None);
            g.chunker.reset();
            g.chunker.set_normalize(norm_tts);
            g.chunker.set_settings(chunker_cfg);
            g.directive_filter = DialogueDirectiveFilter::new();
            g.choice_filter = ChoiceBlockFilter::new();
            g.current_turn_native_choices = None;
            g.current_llm_directive = None;
            g.assistant_full_text.clear();
            g.current_turn_user_text = Some(user_text.to_string());
            g.current_turn_reasoning.clear();
            g.current_turn_tools.clear();
            g.current_item_has_deltas = false;
            g.voice_front_new_round = false;
            g.voice_front_delegated = false;
            g.post_delegation_followup = false;
            let phrase_rx = if speak {
                let (tx, rx) = mpsc::unbounded_channel();
                g.phrase_tx = Some(tx);
                Some(rx)
            } else {
                g.phrase_tx = None;
                None
            };
            if g.response_started_at.is_none() {
                g.response_started_at = Some(Instant::now());
            }
            g.current_turn_stt_ms = g.pending_stt_ms.take();
            g.current_turn_llm_ms = None;
            g.llm_started_at = Some(Instant::now());
            g.first_token_seen = false;
            g.first_audio_seen = false;
            (epoch, phrase_rx)
        };

        let thread_id = match self.ensure_voice_thread().await {
            Ok(tid) => {
                let g = self.inner.lock().await;
                if g.turn_seq != epoch {
                    info!(
                        "Barge-in occurred during create_session (epoch {epoch} != {})",
                        g.turn_seq
                    );
                    return;
                }
                tid
            }
            Err(err) => {
                self.handle_opencode_turn_error(epoch, &err.to_string()).await;
                return;
            }
        };

        // Persist user message before send_prompt so SQLite `seq` strictly precedes the assistant reply.
        // During early-Thinking grace window, stage it in `deferred_db_user_msg` so a hands-free
        // speech merge never leaves an orphan fragment row in SQLite.
        let (pending_user_msg, channel, defer_db_user) = {
            let mut g = self.inner.lock().await;
            (
                g.pending_user_msg.take(),
                g.current_turn_channel,
                g.station_stt_deferred_pending,
            )
        };
        if let Some(db) = self.db() {
            if let Some(db_thread) = self.ensure_active_db_thread().await {
                let (user_msg_id, now_ms) = pending_user_msg.unwrap_or_else(|| {
                    (
                        crate::state::new_message_id(),
                        chrono::Utc::now().timestamp_millis(),
                    )
                });
                let user_chars = user_text.chars().count() as u64;
                let msg = NewMessage {
                    id: user_msg_id,
                    thread_id: db_thread.id.clone(),
                    turn_id: Some(format!("turn-{epoch}")),
                    role: "user".to_string(),
                    kind: Some("chat".to_string()),
                    channel: Some(channel.to_string()),
                    content: user_text.to_string(),
                    reasoning_summary: None,
                    choices_json: None,
                    task_ref_json: None,
                    interrupted: false,
                    latency_json: None,
                    created_at_ms: now_ms,
                    consolidate_eligible: true,
                };
                let bump = ThreadCounterBump {
                    dialogue_turns_delta: 0,
                    turns_since_compact_delta: 0,
                    transcript_chars_delta: user_chars,
                    last_user_turn_at_ms: Some(now_ms),
                    fallback_title: make_thread_title_preview(user_text),
                };
                let msg_to_insert = {
                    let mut g = self.inner.lock().await;
                    if g.turn_seq != epoch {
                        return;
                    }
                    g.current_turn_user_msg_id = Some(msg.id.clone());
                    if defer_db_user && g.station_stt_deferred_pending {
                        g.deferred_db_user_msg = Some((msg, bump));
                        None
                    } else {
                        Some((msg, bump))
                    }
                };
                if let Some((msg, bump)) = msg_to_insert {
                    if let Err(err) = db.insert_message(msg, Some(bump)).await {
                        warn!("Failed to persist OpenCode user message to SQLite: {err}");
                    }
                }
            }
        }

        if self.inner.lock().await.turn_seq != epoch {
            return;
        }

        if let Some(phrase_rx) = phrase_rx {
            let this = Arc::clone(self);
            let handle = tokio::spawn(async move {
                this.run_tts_pipeline(phrase_rx, epoch).await;
            });
            self.inner.lock().await.tts_worker_task = Some(handle);
        }

        self.spawn_interactive_turn_guard(epoch).await;

        let prompt_for_llm = {
            let mgr_opt = self.task_manager.read().unwrap().clone();
            if let Some(mgr) = mgr_opt {
                if let Some(active_header) = mgr.format_active_tasks_context().await {
                    format!("{active_header}\n\n{user_text}")
                } else {
                    user_text.to_string()
                }
            } else {
                user_text.to_string()
            }
        };

        match self
            .opencode
            .send_prompt(&thread_id, &prompt_for_llm, PromptOptions::default())
            .await
        {
            Ok(turn_id) => {
                let stale = {
                    let mut g = self.inner.lock().await;
                    if g.turn_seq != epoch {
                        true
                    } else {
                        g.aborted_opencode_turn_ids.retain(|id| id != &turn_id);
                        self.transition_locked(&mut g, FsmState::Thinking, Some(turn_id.clone()));
                        false
                    }
                };
                if stale {
                    info!("Barge-in occurred while send_prompt was in flight; interrupting {turn_id}");
                    if self.opencode.is_connected() {
                        let _ = self.opencode.interrupt_session(&thread_id).await;
                    }
                } else if self.state_store.active_turn_snapshot().is_none() {
                    self.state_store.set_active_turn(Some(ActiveTurnSnapshot {
                        turn_id,
                        phase: "thinking".to_string(),
                        started_at: unix_ms_now(),
                        reasoning_text: String::new(),
                        steps: Vec::new(),
                        partial_reply: String::new(),
                    }));
                }
            }
            Err(err) => {
                self.handle_opencode_turn_error(epoch, &err.to_string()).await;
            }
        }
    }

    async fn start_voice_front_turn_with_speak(
        self: &Arc<Self>,
        voice_front: Arc<VoiceFrontClient>,
        user_text: &str,
        speak: bool,
    ) {
        let (norm_tts, chunker_cfg) = {
            let vc = self.voice_config.lock().await;
            (vc.tts_normalization.normalizes_tts(), vc.tts_chunker)
        };
        let (
            epoch,
            phrase_rx,
            audio_target,
            turn_channel,
            pending_user_msg,
            turn_id,
            prev_vf_task,
            defer_db_user,
            superseded_ids,
        ) = {
            let mut g = self.inner.lock().await;
            Self::cancel_voice_thread_maintenance_locked(&mut g);
            let epoch = self.bump_turn_seq_locked(&mut g);
            let prev_vf_task = g.voice_front_task.take();
            g.turn_completed = false;
            g.active_opencode_turn_epoch = None;
            g.active_opencode_seen_ids.clear();
            g.current_turn_speak = speak;
            if Self::has_active_realtime_locked(&g) {
                g.realtime_local_fallback_active = true;
            }
            let turn_id = format!("vf-turn-{epoch}");
            self.transition_locked(&mut g, FsmState::Thinking, Some(turn_id.clone()));
            g.chunker.reset();
            g.chunker.set_normalize(norm_tts);
            g.chunker.set_settings(chunker_cfg);
            g.directive_filter = DialogueDirectiveFilter::new();
            g.choice_filter = ChoiceBlockFilter::new();
            g.current_turn_native_choices = None;
            g.current_llm_directive = None;
            g.assistant_full_text.clear();
            g.current_turn_user_text = Some(user_text.to_string());
            g.current_turn_reasoning.clear();
            g.current_turn_tools.clear();
            g.current_item_has_deltas = false;
            g.voice_front_new_round = false;
            g.voice_front_delegated = false;
            g.post_delegation_followup = false;
            let phrase_rx = if speak {
                let (tx, rx) = mpsc::unbounded_channel();
                g.phrase_tx = Some(tx);
                Some(rx)
            } else {
                g.phrase_tx = None;
                None
            };
            if g.response_started_at.is_none() {
                g.response_started_at = Some(Instant::now());
            }
            g.current_turn_stt_ms = g.pending_stt_ms.take();
            g.current_turn_llm_ms = None;
            g.llm_started_at = Some(Instant::now());
            g.first_token_seen = false;
            g.first_audio_seen = false;
            (
                epoch,
                phrase_rx,
                g.turn_audio_target,
                g.current_turn_channel,
                g.pending_user_msg.take(),
                turn_id,
                prev_vf_task,
                g.station_stt_deferred_pending,
                g.superseded_user_msg_ids.clone(),
            )
        };
        abort_join_handle_if_not_current(prev_vf_task);

        self.state_store.set_active_turn(Some(ActiveTurnSnapshot {
            turn_id,
            phase: "thinking".to_string(),
            started_at: unix_ms_now(),
            reasoning_text: String::new(),
            steps: Vec::new(),
            partial_reply: String::new(),
        }));

        // Load clean dialogue history BEFORE inserting the current user message so it is never duplicated.
        let mut recent_history: Vec<FrontHistoryMessage> = Vec::new();
        if let Some(db) = self.db() {
            if let Some(db_thread) = self.ensure_active_db_thread().await {
                if let Ok(rows) = db.get_recent_messages_for_thread(&db_thread.id, 24).await {
                    recent_history = Self::format_front_history_rows(rows, &superseded_ids);
                }

                let (user_msg_id, now_ms) = pending_user_msg.unwrap_or_else(|| {
                    (
                        crate::state::new_message_id(),
                        chrono::Utc::now().timestamp_millis(),
                    )
                });
                let user_chars = user_text.chars().count() as u64;
                let msg = NewMessage {
                    id: user_msg_id,
                    thread_id: db_thread.id.clone(),
                    turn_id: Some(format!("turn-{epoch}")),
                    role: "user".to_string(),
                    kind: Some("chat".to_string()),
                    channel: Some(turn_channel.to_string()),
                    content: user_text.to_string(),
                    reasoning_summary: None,
                    choices_json: None,
                    task_ref_json: None,
                    interrupted: false,
                    latency_json: None,
                    created_at_ms: now_ms,
                    consolidate_eligible: true,
                };
                let bump = ThreadCounterBump {
                    dialogue_turns_delta: 0,
                    turns_since_compact_delta: 0,
                    transcript_chars_delta: user_chars,
                    last_user_turn_at_ms: Some(now_ms),
                    fallback_title: make_thread_title_preview(user_text),
                };
                let msg_to_insert = {
                    let mut g = self.inner.lock().await;
                    if g.turn_seq != epoch {
                        return;
                    }
                    g.current_turn_user_msg_id = Some(msg.id.clone());
                    if defer_db_user && g.station_stt_deferred_pending {
                        g.deferred_db_user_msg = Some((msg, bump));
                        None
                    } else {
                        Some((msg, bump))
                    }
                };
                if let Some((msg, bump)) = msg_to_insert {
                    if let Err(err) = db.insert_message(msg, Some(bump)).await {
                        warn!("Failed to persist VoiceFront user message to SQLite: {err}");
                    }
                }
            }
        }

        if self.inner.lock().await.turn_seq != epoch {
            return;
        }

        if let Some(phrase_rx) = phrase_rx {
            let this = Arc::clone(self);
            let handle = tokio::spawn(async move {
                this.run_tts_pipeline(phrase_rx, epoch).await;
            });
            self.inner.lock().await.tts_worker_task = Some(handle);
        }

        self.spawn_interactive_turn_guard(epoch).await;

        let profile_excerpt = {
            let mem_cfg = self.memory_config.lock().await.clone();
            mem_cfg
                .as_ref()
                .and_then(|cfg| load_profile_instructions(&cfg.obsidian_vault_path))
        };
        let active_work_block = {
            let mgr_opt = self.task_manager.read().unwrap().clone();
            if let Some(mgr) = mgr_opt {
                mgr.format_active_tasks_context().await
            } else {
                None
            }
        };
        let media_hint = Some(format_front_media_hint(
            self.state_store.media_playback_settings(),
        ));
        let prompt_ctx = FrontPromptContext {
            profile_excerpt,
            active_work_block,
            media_hint,
            recent_history,
            user_text: Some(user_text.to_string()),
            brain_event: None,
        };

        let this = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let fsm_delta = Arc::clone(&this);
            let on_delta = Arc::new(move |delta: String| {
                let f = Arc::clone(&fsm_delta);
                Box::pin(async move {
                    f.on_voice_front_delta(epoch, &delta).await;
                }) as Pin<Box<dyn Future<Output = ()> + Send>>
            });
            let fsm_tool = Arc::clone(&this);
            let on_tool = Arc::new(move |ev: ToolCallEvent| {
                let f = Arc::clone(&fsm_tool);
                Box::pin(async move {
                    f.on_voice_front_tool_event(epoch, ev).await;
                }) as Pin<Box<dyn Future<Output = ()> + Send>>
            });

            match voice_front
                .run_turn(&prompt_ctx, audio_target, on_delta, Some(on_tool))
                .await
            {
                Ok(outcome) => {
                    this.finish_voice_front_turn(epoch, outcome).await;
                }
                Err(err) => {
                    this.handle_opencode_turn_error(epoch, &err.to_string())
                        .await;
                }
            }
        });

        let mut g = self.inner.lock().await;
        if g.turn_seq == epoch {
            g.voice_front_task = Some(handle);
        } else {
            handle.abort();
        }
    }

    async fn on_voice_front_delta(&self, epoch: u64, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let (clean_delta, flush_stt_end) = {
            let mut g = self.inner.lock().await;
            if g.turn_seq != epoch || g.turn_completed {
                return;
            }
            if !matches!(g.state, FsmState::Thinking | FsmState::Speaking) {
                return;
            }
            let mut flush_stt = false;
            if !g.first_token_seen {
                g.first_token_seen = true;
                flush_stt = g.station_stt_deferred_pending;
                if let Some(started) = g.llm_started_at {
                    let llm_ms = started.elapsed().as_secs_f64() * 1000.0;
                    g.current_turn_llm_ms = Some(llm_ms);
                    self.state_store.set_turn_latencies(
                        g.current_turn_stt_ms,
                        Some(llm_ms),
                        None,
                        None,
                    );
                }
            }
            if g.voice_front_new_round {
                g.current_llm_directive = None;
                g.voice_front_new_round = false;
            }
            let clean = g.directive_filter.push(delta);
            if let Some(dir) = g.directive_filter.directive() {
                g.current_llm_directive = Some(dir);
            }
            let clean = g.choice_filter.push(&clean);
            if clean.is_empty() {
                drop(g);
                if flush_stt {
                    self.flush_deferred_station_stt_end().await;
                }
                return;
            }
            let mut piece = String::new();
            if !g.current_item_has_deltas {
                if !g.assistant_full_text.is_empty()
                    && !g.assistant_full_text.ends_with(char::is_whitespace)
                    && !clean.starts_with(char::is_whitespace)
                {
                    piece.push(' ');
                }
                g.current_item_has_deltas = true;
            }
            piece.push_str(&clean);
            g.assistant_full_text.push_str(&piece);
            let phrases = g.chunker.feed_chunks(&piece);
            if let Some(tx) = &g.phrase_tx {
                for p in phrases {
                    let _ = tx.send(Some(p));
                }
            }
            (piece, flush_stt)
        };

        if flush_stt_end {
            self.flush_deferred_station_stt_end().await;
        }
        self.state_store.update_active_turn(|t| {
            t.phase = "responding".to_string();
            t.partial_reply.push_str(&clean_delta);
        });
    }

    async fn on_voice_front_tool_event(&self, epoch: u64, ev: ToolCallEvent) {
        let is_finished = ev.finished_at_ms.is_some() || ev.status != "running";
        let (flushed_tail, flush_stt_end) = {
            let mut g = self.inner.lock().await;
            if g.turn_seq != epoch || g.turn_completed {
                return;
            }
            let mut flush_stt = false;
            if (ev.name == "delegate_to_brain" || ev.name == "control_active_work")
                && ev.status != "failed"
            {
                g.voice_front_delegated = true;
                flush_stt = g.station_stt_deferred_pending;
            }
            if ev.name == "delegate_to_brain" {
                if ev.status == "failed" {
                    g.current_llm_directive = None;
                    g.post_delegation_followup = false;
                } else {
                    let allow_post_delegation_fu = g.current_turn_channel == "voice_local"
                        && g.turn_audio_target == ResponseAudioTarget::Station
                        && g.policy.mode != DialogueMode::Off
                        && !self.state_store.is_station_media_audible();
                    if allow_post_delegation_fu {
                        g.post_delegation_followup = true;
                    } else {
                        g.post_delegation_followup = false;
                        g.current_llm_directive = Some(LlmDirective::End);
                    }
                }
            }
            let mut flushed = String::new();
            if is_finished {
                // Flush and reset the directive filter between tool rounds so Round N+1 cannot
                // re-latch Round N's directive and always gets a whitespace separator.
                let rem = g.directive_filter.finish();
                if !rem.is_empty() {
                    let clean_rem = g.choice_filter.push(&rem);
                    if !clean_rem.is_empty() {
                        g.assistant_full_text.push_str(&clean_rem);
                        let phrases = g.chunker.feed_chunks(&clean_rem);
                        if let Some(tx) = &g.phrase_tx {
                            for p in phrases {
                                let _ = tx.send(Some(p));
                            }
                        }
                        flushed = clean_rem;
                    }
                }
                g.directive_filter = DialogueDirectiveFilter::new();
                g.current_item_has_deltas = false;
                g.voice_front_new_round = true;

                let summary = ev
                    .result_preview
                    .clone()
                    .unwrap_or_else(|| ev.status.clone());
                g.current_turn_tools.push(ToolCallSummary {
                    name: ev.name.clone(),
                    summary,
                });
            }
            (flushed, flush_stt)
        };
        if flush_stt_end {
            self.flush_deferred_station_stt_end().await;
        }
        if !flushed_tail.is_empty() {
            self.state_store.update_active_turn(|t| {
                t.partial_reply.push_str(&flushed_tail);
            });
        }

        if !is_finished {
            let step_id = if ev.call_id.is_empty() {
                format!("vf-tool-{}", unix_ms_now())
            } else {
                ev.call_id.clone()
            };
            let label = ev.name.clone();
            let detail = ev.args_json.clone();
            let args_json = ev.args_json.clone();
            self.state_store.update_active_turn(|t| {
                if t.phase != "responding" {
                    t.phase = "calling_tool".to_string();
                }
                if !t.steps.iter().any(|s| s.id == step_id) {
                    t.steps.push(ThinkingStep {
                        id: step_id,
                        kind: ThinkingStepKind::Tool,
                        label,
                        detail,
                        args_json,
                        result_preview: None,
                        command: ev.command.clone(),
                        exit_code: None,
                        error: None,
                        status: ThinkingStepStatus::Running,
                        started_at: ev.started_at_ms.max(0) as u64,
                        finished_at: None,
                        duration_ms: None,
                    });
                }
            });
        } else {
            let is_failed = ev.status == "failed";
            let summary = ev
                .result_preview
                .as_deref()
                .unwrap_or(ev.status.as_str());
            let ev_call_id = ev.call_id.clone();
            let ev_name = ev.name.clone();
            let ev_args = ev.args_json.clone();
            let ev_res = ev.result_preview.clone();
            self.state_store.update_active_turn(|t| {
                complete_thinking_step(&mut t.steps, &ev_name, summary, is_failed);
                let idx = (!ev_call_id.is_empty())
                    .then(|| t.steps.iter().rposition(|s| s.id == ev_call_id))
                    .flatten()
                    .or_else(|| t.steps.iter().rposition(|s| s.label == ev_name));
                if let Some(i) = idx {
                    let step = &mut t.steps[i];
                    if ev_args.is_some() {
                        step.args_json = ev_args;
                    }
                    if ev_res.is_some() {
                        step.result_preview = ev_res;
                    }
                }
                if t.phase == "calling_tool" {
                    t.phase = "thinking".to_string();
                }
            });
        }

        self.persist_tool_call_event_to_db(format!("turn-{epoch}"), ev)
            .await;
    }

    async fn persist_tool_call_event_to_db(&self, resolved_turn_id: String, ev: ToolCallEvent) {
        let Some(db) = self.db() else {
            return;
        };
        let Some(db_thread) = self.ensure_active_db_thread().await else {
            return;
        };
        let call_id_opt = (!ev.call_id.trim().is_empty()).then_some(ev.call_id.clone());
        let is_finished = ev.finished_at_ms.is_some() || ev.status != "running";
        if !is_finished {
            let start = NewToolCallStart {
                thread_id: db_thread.id,
                turn_id: Some(resolved_turn_id),
                message_seq: None,
                call_id: call_id_opt,
                kind: Some(ev.kind),
                name: ev.name,
                args_json: ev.args_json,
                status: ev.status,
                started_at_ms: ev.started_at_ms,
            };
            if let Err(err) = db.upsert_tool_call_start(start).await {
                warn!("Failed to persist tool call start to SQLite: {err}");
            }
        } else {
            let finished_at = ev.finished_at_ms.unwrap_or(ev.started_at_ms);
            let finish = ToolCallFinish {
                thread_id: db_thread.id.clone(),
                turn_id: Some(resolved_turn_id.clone()),
                call_id: call_id_opt.clone(),
                name: Some(ev.name.clone()),
                args_json: ev.args_json.clone(),
                result_preview: ev.result_preview.clone(),
                status: ev.status.clone(),
                finished_at_ms: finished_at,
                duration_ms: ev.duration_ms,
            };
            match db.finish_tool_call(finish.clone()).await {
                Ok(true) => {}
                Ok(false) => {
                    let start = NewToolCallStart {
                        thread_id: db_thread.id,
                        turn_id: Some(resolved_turn_id),
                        message_seq: None,
                        call_id: call_id_opt,
                        kind: Some(ev.kind),
                        name: ev.name,
                        args_json: ev.args_json,
                        status: "running".to_string(),
                        started_at_ms: ev.started_at_ms,
                    };
                    if db.upsert_tool_call_start(start).await.is_ok() {
                        let _ = db.finish_tool_call(finish).await;
                    }
                }
                Err(err) => {
                    warn!("Failed to persist tool call finish to SQLite: {err}");
                }
            }
        }
    }

    async fn finish_voice_front_turn(
        self: &Arc<Self>,
        epoch: u64,
        outcome: FrontTurnOutcome,
    ) {
        let norm_mode = self.tts_normalization_mode().await;
        let (transcript_info, schedule_maintenance, force_exit_followup) = {
            let mut g = self.inner.lock().await;
            if g.turn_seq != epoch || g.turn_completed {
                return;
            }
            let mut force_exit_followup = false;
            if outcome.delegated_async {
                g.voice_front_delegated = true;
                let allow_post_delegation_fu = g.current_turn_channel == "voice_local"
                    && g.turn_audio_target == ResponseAudioTarget::Station
                    && g.policy.mode != DialogueMode::Off
                    && !self.state_store.is_station_media_audible();
                if allow_post_delegation_fu {
                    // Open a short 3.0s follow-up window right after delegation ack so the user
                    // can add quick clarifications without repeating the wake word.
                    g.post_delegation_followup = true;
                    if g.state == FsmState::FollowUp {
                        let elapsed = g
                            .followup_started_at
                            .map(|s| s.elapsed().as_secs_f32())
                            .unwrap_or(0.0);
                        let rem = (POST_DELEGATION_FOLLOWUP_SEC - elapsed).max(0.05);
                        g.followup_window_sec = POST_DELEGATION_FOLLOWUP_SEC;
                        self.spawn_followup_timeout_locked(
                            &mut g,
                            rem,
                            "Post-delegation follow-up window timed out",
                        );
                    }
                } else {
                    g.post_delegation_followup = false;
                    // Force immediate un-duck + send_run_end() when media is playing or non-Station.
                    g.current_llm_directive = Some(LlmDirective::End);
                    if g.state == FsmState::FollowUp {
                        force_exit_followup = true;
                    }
                }
            }
            let turn_channel = g.current_turn_channel;
            g.turn_completed = true;
            g.active_turn_id = None;
            abort_join_handle_if_not_current(g.turn_guard_task.take());
            self.state_store.set_fsm_state(g.state.as_str(), Some(None));

            let rem = g.directive_filter.finish();
            if !outcome.delegated_async {
                if let Some(dir) = g.directive_filter.directive() {
                    g.current_llm_directive = Some(dir);
                }
            }
            let mut rem = g.choice_filter.push(&rem);
            rem.push_str(&g.choice_filter.finish());
            if !rem.is_empty() {
                g.assistant_full_text.push_str(&rem);
                let extra = g.chunker.feed_chunks(&rem);
                if let Some(tx) = &g.phrase_tx {
                    for p in extra {
                        let _ = tx.send(Some(p));
                    }
                }
            }
            let tails = g.chunker.flush_chunks();
            if let Some(tx) = g.phrase_tx.take() {
                for tail in tails {
                    let _ = tx.send(Some(tail));
                }
                let _ = tx.send(None);
            }
            g.current_item_has_deltas = false;

            let choices = g
                .current_turn_native_choices
                .take()
                .or_else(|| g.choice_filter.choices());
            let was_silent_turn = !g.current_turn_speak;
            // Fallback to `outcome.text` if an ultra-fast announcement returned to Idle and
            // cleared `g.assistant_full_text` before `finish_voice_front_turn` ran.
            let raw_full = if g.assistant_full_text.trim().is_empty() && !outcome.text.trim().is_empty() {
                let mut df = DialogueDirectiveFilter::new();
                let mut c = df.push(&outcome.text);
                c.push_str(&df.finish());
                let mut cf = ChoiceBlockFilter::new();
                let mut clean = cf.push(&c);
                clean.push_str(&cf.finish());
                clean
            } else {
                g.assistant_full_text.clone()
            };
            let full = Self::format_assistant_chat_text(&raw_full, norm_mode);
            let user_text = g.current_turn_user_text.take().unwrap_or_default();
            let reasoning = std::mem::take(&mut g.current_turn_reasoning);
            let tools = std::mem::take(&mut g.current_turn_tools);
            let total_ms = g
                .response_started_at
                .or(g.utterance_started_at)
                .map(|t| t.elapsed().as_secs_f64() * 1000.0);
            if was_silent_turn {
                g.current_turn_speak = true;
                g.response_started_at = None;
                g.utterance_started_at = None;
                if let Some(tx) = g.web_reply_waiter.take() {
                    let _ = tx.send(Ok(full.clone()));
                }
                self.transition_locked(&mut g, FsmState::Idle, None);
            }
            let info_opt = if full.is_empty() && choices.is_none() {
                None
            } else {
                Some((
                    full,
                    total_ms,
                    user_text,
                    reasoning,
                    tools,
                    choices,
                    turn_channel,
                ))
            };
            (info_opt, g.state == FsmState::Idle, force_exit_followup)
        };

        if force_exit_followup {
            self.return_to_idle_with_reason(Some(CloseReason::LlmEnded))
                .await;
            self.after_return_to_idle_realtime().await;
        }
        self.flush_deferred_station_stt_end().await;

        let active_turn_opt = self.state_store.active_turn_snapshot();
        self.state_store.clear_active_turn();

        if let Some((full_text, total_ms, user_text, reasoning, tools, choices, turn_channel)) =
            transcript_info
        {
            let now = unix_ms_now();
            let mut thinking: Vec<ThinkingStep> = active_turn_opt
                .as_ref()
                .map(|t| t.steps.clone())
                .unwrap_or_default();
            for step in &mut thinking {
                if step.status == ThinkingStepStatus::Running {
                    step.status = ThinkingStepStatus::Completed;
                    step.finished_at = Some(now);
                    step.duration_ms = Some(now.saturating_sub(step.started_at));
                }
            }
            let resolved_turn_id = Some(format!("turn-{epoch}"));
            let asst_msg_id = crate::state::new_message_id();
            let asst_now_ms = chrono::Utc::now().timestamp_millis();

            if let Some(db) = self.db() {
                if let Some(db_thread) = self.ensure_active_db_thread().await {
                    let db_turn_key = format!("turn-{epoch}");
                    let choices_json = choices
                        .as_ref()
                        .and_then(|c| serde_json::to_string(c).ok());
                    let latency_json = total_ms.map(|ms| {
                        serde_json::json!({ "total_ms": (ms * 10.0).round() / 10.0 }).to_string()
                    });
                    let msg = NewMessage {
                        id: asst_msg_id.clone(),
                        thread_id: db_thread.id.clone(),
                        turn_id: Some(db_turn_key.clone()),
                        role: "assistant".to_string(),
                        kind: Some("chat".to_string()),
                        channel: Some(turn_channel.to_string()),
                        content: full_text.clone(),
                        reasoning_summary: None,
                        choices_json,
                        task_ref_json: None,
                        interrupted: false,
                        latency_json,
                        created_at_ms: asst_now_ms,
                        consolidate_eligible: true,
                    };
                    let bump = ThreadCounterBump {
                        dialogue_turns_delta: 1,
                        turns_since_compact_delta: 1,
                        transcript_chars_delta: full_text.chars().count() as u64,
                        last_user_turn_at_ms: Some(asst_now_ms),
                        fallback_title: None,
                    };
                    match db.insert_message(msg, Some(bump)).await {
                        Ok(seq) => {
                            let _ = db
                                .attach_turn_tool_calls_to_message(&db_thread.id, &db_turn_key, seq)
                                .await;
                            if let Ok(Some(fresh)) = db.get_thread(&db_thread.id).await {
                                self.inner.lock().await.active_thread = Some(fresh);
                            }
                        }
                        Err(err) => {
                            warn!("Failed to persist VoiceFront assistant message to SQLite: {err}");
                        }
                    }
                }
            }

            self.state_store.add_assistant_transcript_with_meta(
                Some(asst_msg_id),
                Some(asst_now_ms),
                &full_text,
                total_ms,
                resolved_turn_id,
                None,
                thinking,
                choices,
            );
            self.archive_turn_if_enabled(HistoryTurnEntry::now(
                user_text,
                reasoning,
                tools,
                full_text,
            ))
            .await;
        }

        if schedule_maintenance && self.state() == FsmState::Idle {
            self.sync_background_work_led().await;
            if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade) {
                this.schedule_idle_coordinator().await;
                this.after_return_to_idle_realtime().await;
            }
        }
    }

    async fn load_front_prompt_base(&self) -> (Vec<FrontHistoryMessage>, Option<String>, Option<String>, Option<String>) {
        let mut recent_history: Vec<FrontHistoryMessage> = Vec::new();
        let superseded_ids = self.inner.lock().await.superseded_user_msg_ids.clone();
        if let Some(db) = self.db() {
            if let Some(db_thread) = self.ensure_active_db_thread().await {
                if let Ok(rows) = db.get_recent_messages_for_thread(&db_thread.id, 24).await {
                    recent_history = Self::format_front_history_rows(rows, &superseded_ids);
                }
            }
        }
        let profile_excerpt = {
            let mem_cfg = self.memory_config.lock().await.clone();
            mem_cfg
                .as_ref()
                .and_then(|cfg| load_profile_instructions(&cfg.obsidian_vault_path))
        };
        let active_work_block = {
            let mgr_opt = self.task_manager.read().unwrap().clone();
            if let Some(mgr) = mgr_opt {
                mgr.format_active_tasks_context().await
            } else {
                None
            }
        };
        let media_hint = Some(format_front_media_hint(
            self.state_store.media_playback_settings(),
        ));
        (recent_history, profile_excerpt, active_work_block, media_hint)
    }

    async fn persist_worker_steps_to_db(
        db: &ConversationDb,
        thread_id: &str,
        turn_id: &str,
        message_seq: i64,
        task_id: &str,
        steps: &[ThinkingStep],
    ) {
        for (idx, step) in steps.iter().enumerate() {
            let call_id = format!("{task_id}:{}:{idx}", step.id);
            let kind = match step.kind {
                ThinkingStepKind::Command => "command",
                ThinkingStepKind::Reasoning => "reasoning",
                ThinkingStepKind::Approval => "approval",
                ThinkingStepKind::Tool => "tool",
            };
            let status = match step.status {
                ThinkingStepStatus::Running => "running",
                ThinkingStepStatus::Failed => "failed",
                ThinkingStepStatus::Completed => "completed",
            };
            let step_args = step.args_json.clone().or_else(|| step.detail.clone());
            let step_result = step.result_preview.clone().or_else(|| step.detail.clone());
            let start = NewToolCallStart {
                thread_id: thread_id.to_string(),
                turn_id: Some(turn_id.to_string()),
                message_seq: Some(message_seq),
                call_id: Some(call_id.clone()),
                kind: Some(kind.to_string()),
                name: step.label.clone(),
                args_json: step_args.clone(),
                status: "running".to_string(),
                started_at_ms: step.started_at as i64,
            };
            if db.upsert_tool_call_start(start).await.is_ok() {
                let finish = ToolCallFinish {
                    thread_id: thread_id.to_string(),
                    turn_id: Some(turn_id.to_string()),
                    call_id: Some(call_id),
                    name: Some(step.label.clone()),
                    args_json: step_args,
                    result_preview: step_result,
                    status: status.to_string(),
                    finished_at_ms: step.finished_at.unwrap_or(step.started_at) as i64,
                    duration_ms: step.duration_ms.map(|d| d as i64),
                };
                let _ = db.finish_tool_call(finish).await;
            }
        }
    }

    /// Persist a silent assistant turn for a completed media-playback worker when Station 2
    /// audio is already audible (no TTS, no ducking, `consolidate_eligible = false`).
    pub async fn record_silent_worker_completion(&self, payload: TaskCompletionPayload) {
        if self.active_voice_front().is_none() {
            return;
        }
        let raw_summary = payload.summary.trim();
        let has_cyrillic = raw_summary
            .chars()
            .any(|c| ('\u{0400}'..='\u{04FF}').contains(&c));
        let text = if raw_summary.is_empty()
            || raw_summary == "Задача успешно выполнена."
            || !has_cyrillic
        {
            format!("Включил: {}.", payload.title)
        } else {
            raw_summary.to_string()
        };
        let reasoning = payload
            .reasoning_summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_utf8_bytes(s, 8192));
        let msg_id = crate::state::new_message_id();
        let now_ms = chrono::Utc::now().timestamp_millis();
        let turn_id = format!("worker-{}", payload.task_id);

        if let Some(db) = self.db() {
            if let Some(db_thread) = self.ensure_active_db_thread().await {
                let latency_json = payload.duration_ms.map(|ms| {
                    serde_json::json!({ "total_ms": (ms * 10.0).round() / 10.0 }).to_string()
                });
                let msg = NewMessage {
                    id: msg_id.clone(),
                    thread_id: db_thread.id.clone(),
                    turn_id: Some(turn_id.clone()),
                    role: "assistant".to_string(),
                    kind: Some("chat".to_string()),
                    channel: Some("voice_local".to_string()),
                    content: text.clone(),
                    reasoning_summary: reasoning.clone(),
                    choices_json: None,
                    task_ref_json: None,
                    interrupted: false,
                    latency_json,
                    created_at_ms: now_ms,
                    consolidate_eligible: false,
                };
                match db.insert_message(msg, None).await {
                    Ok(seq) => {
                        Self::persist_worker_steps_to_db(
                            &db,
                            &db_thread.id,
                            &turn_id,
                            seq,
                            &payload.task_id,
                            &payload.steps,
                        )
                        .await;
                    }
                    Err(err) => {
                        warn!("Failed to persist silent media worker assistant message: {err}");
                    }
                }
            }
        }

        self.state_store.add_assistant_transcript_with_meta(
            Some(msg_id),
            Some(now_ms),
            text,
            payload.duration_ms,
            Some(turn_id),
            reasoning,
            payload.steps,
            None,
        );
    }

    /// Deliver a ready batch from `GentleNotificationQueue`:
    /// - `waiting_approval`: enters hands-free `FsmState::AwaitingApproval` and speaks with
    ///   `start_conversation = true` on Station 2.
    /// - Completed / failed / `[ASK_USER]` workers: narrates naturally through `VoiceFrontClient`
    ///   when enabled, persisting ONE `role: "assistant"` bubble with worker steps & reasoning
    ///   inline (falling back to legacy `system_notice` speech when `VoiceFrontClient` is disabled).
    pub async fn deliver_background_notification_batch(
        self: &Arc<Self>,
        items: Vec<PendingNotification>,
        target: ResponseAudioTarget,
    ) -> bool {
        if items.is_empty() {
            return false;
        }
        let (approvals, others): (Vec<PendingNotification>, Vec<PendingNotification>) = items
            .into_iter()
            .partition(|n| n.status == "waiting_approval");

        if !approvals.is_empty() {
            for appr in &approvals {
                match self.announce_background_approval(appr, target).await {
                    ApprovalAnnounceOutcome::Announced => return true,
                    ApprovalAnnounceOutcome::RetryLater => return false,
                    ApprovalAnnounceOutcome::Stale => continue,
                }
            }
            if others.is_empty() {
                // Approval was already resolved/expired or has no voice target; consume it so
                // GentleNotificationQueue does not spin retrying a stale approval.
                return true;
            }
        }
        if others.is_empty() {
            return false;
        }

        if let Some(vf) = self.active_voice_front() {
            return self.narrate_background_items(vf, others, target).await;
        }

        // Legacy fallback when VoiceFrontClient is disabled / mock mode.
        if !self.can_deliver_background_notification() {
            return false;
        }
        let phrase = GentleNotificationQueue::format_batch_phrase(&others);
        if phrase.is_empty() {
            return true;
        }
        let spoken = self.speak_one_shot_for_target(&phrase, false, target).await;
        if !spoken && !self.can_deliver_background_notification() {
            // Interrupted by barge-in; retry later without persisting a duplicate notice.
            return false;
        }
        let msg_id = crate::state::new_message_id();
        let now_ms = chrono::Utc::now().timestamp_millis();
        self.state_store.add_transcript_with_meta(
            Some(msg_id.clone()),
            Some(now_ms),
            "assistant",
            &phrase,
            None,
        );
        self.record_non_dialogue_message_with_meta(
            Some(msg_id),
            Some(now_ms),
            "assistant",
            "system_notice",
            "notification",
            &phrase,
            None,
        )
        .await;
        true
    }

    async fn announce_background_approval(
        &self,
        item: &PendingNotification,
        target: ResponseAudioTarget,
    ) -> ApprovalAnnounceOutcome {
        let mut resolved_aid = item.approval_id.clone();
        if let Some(ref aid) = resolved_aid {
            // Wait briefly for `handle_approval_request` to register the approval in StateStore.
            let mut rec = self.state_store.get_approval(aid);
            for _ in 0..16 {
                if rec.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
                rec = self.state_store.get_approval(aid);
            }
            if let Some(r) = rec {
                if r.status != "pending" {
                    return ApprovalAnnounceOutcome::Stale;
                }
            }
        } else {
            resolved_aid = self
                .state_store
                .get_pending_approval()
                .map(|r| r.approval_id);
        }
        let Some(aid) = resolved_aid else {
            return ApprovalAnnounceOutcome::Stale;
        };

        let (eff_target, new_sid) = {
            let mut g = self.inner.lock().await;
            if !Self::can_deliver_background_notification_locked(&g) {
                return ApprovalAnnounceOutcome::RetryLater;
            }
            if !self.is_approval_still_pending(&aid) {
                return ApprovalAnnounceOutcome::Stale;
            }
            let eff = Self::resolve_deferred_audio_target_locked(&g, target);
            if eff == ResponseAudioTarget::None {
                return ApprovalAnnounceOutcome::Stale;
            }
            if g.state == FsmState::Listening {
                Self::cancel_realtime_watchdog_locked(&mut g);
                g.realtime_turn_active = false;
            }
            let sid = Uuid::new_v4();
            g.active_approval_id = Some(aid.clone());
            g.bg_approval_target = Some(eff);
            g.audio_buffer.clear();
            g.session_id = sid;
            g.utterance_finalized = false;
            self.transition_locked(&mut g, FsmState::AwaitingApproval, None);
            (eff, sid)
        };

        let _ = self.ml.vad_reset(&new_sid.to_string()).await;
        if eff_target == ResponseAudioTarget::Station {
            self.sync_background_work_led().await;
            self.set_ducking(true).await;
        }

        let prompt = match item
            .approval_action
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(action) => format!(
                "Для задачи «{}» нужно разрешение на команду {}. Сказать «подтверждаю» или «отмена»?",
                item.title, action
            ),
            None => format!(
                "Задача «{}» ждёт вашего подтверждения. Сказать «подтверждаю» или «отмена»?",
                item.title
            ),
        };
        let msg_id = crate::state::new_message_id();
        let now_ms = chrono::Utc::now().timestamp_millis();
        self.state_store.add_transcript_with_meta(
            Some(msg_id.clone()),
            Some(now_ms),
            "assistant",
            &prompt,
            None,
        );
        self.record_non_dialogue_message_with_meta(
            Some(msg_id),
            Some(now_ms),
            "assistant",
            "approval",
            "notification",
            &prompt,
            None,
        )
        .await;

        // Re-check before opening Station 2's mic in case approval resolved/timed out during setup.
        if !self.is_approval_still_pending(&aid) {
            let need_idle = {
                let mut g = self.inner.lock().await;
                let owns = g.active_approval_id.as_deref() == Some(aid.as_str());
                if owns {
                    g.active_approval_id = None;
                    g.bg_approval_target = None;
                }
                g.state == FsmState::AwaitingApproval && (owns || g.active_approval_id.is_none())
            };
            if need_idle {
                self.return_to_idle().await;
                if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade) {
                    this.after_return_to_idle_realtime().await;
                }
            }
            return ApprovalAnnounceOutcome::Stale;
        }

        let spoken = self
            .speak_one_shot_for_target(
                &prompt,
                eff_target == ResponseAudioTarget::Station,
                eff_target,
            )
            .await;

        // Re-check after announce: if approval resolved/timed out while announce was playing,
        // return to Idle or close Station 2's newly opened mic so it never stays open.
        if !self.is_approval_still_pending(&aid) {
            let cleanup_mode = {
                let mut g = self.inner.lock().await;
                let owns = g.active_approval_id.as_deref() == Some(aid.as_str());
                if owns {
                    g.active_approval_id = None;
                    g.bg_approval_target = None;
                }
                if g.state == FsmState::AwaitingApproval && (owns || g.active_approval_id.is_none())
                {
                    1
                } else if g.state == FsmState::Idle
                    && eff_target == ResponseAudioTarget::Station
                    && spoken
                    && Self::current_web_live_target_locked(&g).is_none()
                {
                    2
                } else {
                    0
                }
            };
            if cleanup_mode == 1 {
                self.return_to_idle().await;
                if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade) {
                    this.after_return_to_idle_realtime().await;
                }
            } else if cleanup_mode == 2 {
                self.close_orphaned_station_mic_if_idle().await;
            }
            return ApprovalAnnounceOutcome::Stale;
        }

        if !spoken {
            let need_idle = {
                let mut g = self.inner.lock().await;
                if g.state == FsmState::AwaitingApproval
                    && g.active_approval_id.as_deref() == Some(aid.as_str())
                {
                    g.active_approval_id = None;
                    g.bg_approval_target = None;
                    true
                } else {
                    false
                }
            };
            if need_idle {
                self.return_to_idle().await;
            }
            return ApprovalAnnounceOutcome::RetryLater;
        }

        ApprovalAnnounceOutcome::Announced
    }

    fn safe_narration_fallback_phrase(items: &[PendingNotification], is_ask_user: bool) -> String {
        if is_ask_user {
            "Мне нужно твоё уточнение, посмотри, пожалуйста, в чате.".to_string()
        } else if items.iter().any(|i| i.status == "failed") {
            "Не удалось выполнить запрос, подробности есть в чате.".to_string()
        } else {
            "Готово, я закончил — подробности можно посмотреть в чате.".to_string()
        }
    }

    async fn narrate_background_items(
        self: &Arc<Self>,
        voice_front: Arc<VoiceFrontClient>,
        items: Vec<PendingNotification>,
        target: ResponseAudioTarget,
    ) -> bool {
        let is_ask_user = items.len() == 1 && items[0].ask_user;
        let primary_task_id = items[0].task_id.clone();
        let all_media_playback = items.iter().all(|i| i.is_media_playback);
        let consolidate_eligible = !is_ask_user
            && !all_media_playback
            && items.iter().any(|i| {
                i.status == "completed"
                    && !i.is_media_playback
                    && i.summary.trim() != "Задача успешно выполнена."
                    && i.summary
                        .trim()
                        .chars()
                        .filter(|c| c.is_alphanumeric())
                        .count()
                        >= 4
            });

        let mut merged_steps: Vec<ThinkingStep> = Vec::new();
        let mut reasoning_parts: Vec<String> = Vec::new();
        let mut max_duration_ms: Option<f64> = None;
        for item in &items {
            merged_steps.extend(item.steps.iter().cloned());
            if let Some(r) = item
                .reasoning_summary
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                reasoning_parts.push(r.to_string());
            }
            if let Some(d) = item.duration_ms {
                max_duration_ms = Some(max_duration_ms.map_or(d, |cur| cur.max(d)));
            }
        }
        let worker_reasoning = if reasoning_parts.is_empty() {
            None
        } else {
            Some(truncate_utf8_bytes(&reasoning_parts.join("\n\n"), 8192))
        };

        let brain_event = if is_ask_user {
            BrainNarrationEvent::AskUser {
                task_id: items[0].task_id.clone(),
                title: items[0].title.clone(),
                question: items[0].summary.clone(),
            }
        } else if items.len() == 1 {
            BrainNarrationEvent::Result {
                task_id: items[0].task_id.clone(),
                title: items[0].title.clone(),
                status: items[0].status.clone(),
                summary: items[0].summary.clone(),
            }
        } else {
            let titles = items
                .iter()
                .map(|i| i.title.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let status = if items.iter().any(|i| i.status == "failed") {
                "failed".to_string()
            } else {
                "completed".to_string()
            };
            let summary = items
                .iter()
                .map(|i| format!("- {} ({}): {}", i.title, i.status, i.summary.trim()))
                .collect::<Vec<_>>()
                .join("\n");
            BrainNarrationEvent::Result {
                task_id: primary_task_id.clone(),
                title: titles,
                status,
                summary,
            }
        };

        let (norm_tts, chunker_cfg) = {
            let vc = self.voice_config.lock().await;
            (vc.tts_normalization.normalizes_tts(), vc.tts_chunker)
        };

        let setup = {
            let mut g = self.inner.lock().await;
            if !Self::can_deliver_background_notification_locked(&g) {
                return false;
            }
            if g.state == FsmState::Listening {
                Self::cancel_realtime_watchdog_locked(&mut g);
                g.realtime_turn_active = false;
                g.audio_buffer.clear();
                g.utterance_finalized = true;
            }
            Self::cancel_voice_thread_maintenance_locked(&mut g);
            let eff_target = Self::resolve_deferred_audio_target_locked(&g, target);
            let should_speak = Self::can_deliver_audio_locked(&g, eff_target)
                && eff_target != ResponseAudioTarget::None;
            let epoch = self.bump_turn_seq_locked(&mut g);
            let prev_vf_task = g.voice_front_task.take();
            let turn_id = format!("vf-narr-{epoch}");
            g.turn_completed = false;
            g.active_opencode_turn_epoch = None;
            g.active_opencode_seen_ids.clear();
            g.current_turn_speak = should_speak;
            g.turn_audio_target = eff_target;
            g.current_turn_channel = match eff_target {
                ResponseAudioTarget::Station => "voice_local",
                ResponseAudioTarget::WebLive(_) => "voice_web",
                ResponseAudioTarget::None => "web_chat",
            };
            g.current_is_local_command = false;
            g.current_user_act = UserDialogueAct::ConversationalOrConfirmation;
            g.current_llm_directive = if is_ask_user {
                Some(LlmDirective::Ask)
            } else {
                None
            };
            self.transition_locked(&mut g, FsmState::Thinking, Some(turn_id.clone()));
            g.chunker.reset();
            g.chunker.set_normalize(norm_tts);
            g.chunker.set_settings(chunker_cfg);
            g.directive_filter = DialogueDirectiveFilter::new();
            g.choice_filter = ChoiceBlockFilter::new();
            g.current_turn_native_choices = None;
            g.assistant_full_text.clear();
            g.current_turn_user_text = None;
            g.current_turn_reasoning.clear();
            g.current_turn_tools.clear();
            g.current_item_has_deltas = false;
            g.voice_front_new_round = false;
            let phrase_rx = if should_speak {
                let (tx, rx) = mpsc::unbounded_channel();
                g.phrase_tx = Some(tx);
                Some(rx)
            } else {
                g.phrase_tx = None;
                None
            };
            g.response_started_at = Some(Instant::now());
            g.llm_started_at = Some(Instant::now());
            g.first_token_seen = false;
            g.first_audio_seen = false;
            (
                epoch,
                phrase_rx,
                eff_target,
                should_speak,
                g.current_turn_channel,
                turn_id,
                prev_vf_task,
            )
        };
        let (epoch, phrase_rx, eff_target, should_speak, turn_channel, turn_id, prev_vf_task) =
            setup;
        abort_join_handle_if_not_current(prev_vf_task);

        if should_speak && eff_target == ResponseAudioTarget::Station {
            self.sync_background_work_led().await;
            self.set_ducking(true).await;
        }

        self.state_store.set_active_turn(Some(ActiveTurnSnapshot {
            turn_id: turn_id.clone(),
            phase: "responding".to_string(),
            started_at: unix_ms_now(),
            reasoning_text: String::new(),
            steps: merged_steps.clone(),
            partial_reply: String::new(),
        }));

        if let Some(phrase_rx) = phrase_rx {
            let this = Arc::clone(self);
            let handle = tokio::spawn(async move {
                this.run_tts_pipeline(phrase_rx, epoch).await;
            });
            self.inner.lock().await.tts_worker_task = Some(handle);
        }

        let (recent_history, profile_excerpt, active_work_block, media_hint) =
            self.load_front_prompt_base().await;
        let prompt_ctx = FrontPromptContext {
            profile_excerpt,
            active_work_block,
            media_hint,
            recent_history,
            user_text: None,
            brain_event: Some(brain_event),
        };

        let (res_tx, res_rx) = tokio::sync::oneshot::channel();
        let this_task = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let fsm_delta = Arc::clone(&this_task);
            let on_delta = Arc::new(move |delta: String| {
                let f = Arc::clone(&fsm_delta);
                Box::pin(async move {
                    f.on_voice_front_delta(epoch, &delta).await;
                }) as Pin<Box<dyn Future<Output = ()> + Send>>
            });
            let res = voice_front.narrate_brain_event(&prompt_ctx, on_delta).await;
            let _ = res_tx.send(res);
        });
        {
            let mut g = self.inner.lock().await;
            if g.turn_seq == epoch {
                g.voice_front_task = Some(handle);
            } else {
                handle.abort();
                return false;
            }
        }

        let narration_res = match res_rx.await {
            Ok(r) => r,
            Err(_) => {
                // Aborted by barge-in or shutdown; leave active barge-in state untouched.
                return false;
            }
        };

        match narration_res {
            Ok(completion) => {
                let norm_mode = self.tts_normalization_mode().await;
                let (full_text, latency_ms, schedule_maintenance) = {
                    let mut g = self.inner.lock().await;
                    if g.turn_seq != epoch || g.turn_completed {
                        return false;
                    }
                    g.turn_completed = true;
                    g.active_turn_id = None;
                    if is_ask_user {
                        g.current_llm_directive = Some(LlmDirective::Ask);
                    }
                    let rem = g.directive_filter.finish();
                    if !is_ask_user {
                        if let Some(dir) = g.directive_filter.directive() {
                            g.current_llm_directive = Some(dir);
                        }
                    }
                    let mut rem = g.choice_filter.push(&rem);
                    rem.push_str(&g.choice_filter.finish());
                    if !rem.is_empty() {
                        g.assistant_full_text.push_str(&rem);
                        let extra = g.chunker.feed_chunks(&rem);
                        if let Some(tx) = &g.phrase_tx {
                            for p in extra {
                                let _ = tx.send(Some(p));
                            }
                        }
                    }
                    if g.assistant_full_text.trim().is_empty()
                        && !completion.text.trim().is_empty()
                    {
                        let mut df = DialogueDirectiveFilter::new();
                        let mut c = df.push(&completion.text);
                        c.push_str(&df.finish());
                        let mut cf = ChoiceBlockFilter::new();
                        let mut clean = cf.push(&c);
                        clean.push_str(&cf.finish());
                        if !clean.trim().is_empty() {
                            g.assistant_full_text.push_str(&clean);
                            let extra = g.chunker.feed_chunks(&clean);
                            if let Some(tx) = &g.phrase_tx {
                                for p in extra {
                                    let _ = tx.send(Some(p));
                                }
                            }
                        }
                    }
                    if g.assistant_full_text.trim().is_empty() {
                        warn!(
                            task_id = %primary_task_id,
                            "VoiceFront narration returned empty text; using safe Russian fallback phrase"
                        );
                        let fallback = Self::safe_narration_fallback_phrase(&items, is_ask_user);
                        g.assistant_full_text = fallback.clone();
                        let extra = g.chunker.feed_chunks(&fallback);
                        if let Some(tx) = &g.phrase_tx {
                            for p in extra {
                                let _ = tx.send(Some(p));
                            }
                        }
                    }
                    let tails = g.chunker.flush_chunks();
                    if let Some(tx) = g.phrase_tx.take() {
                        for tail in tails {
                            let _ = tx.send(Some(tail));
                        }
                        let _ = tx.send(None);
                    }
                    g.current_item_has_deltas = false;

                    let raw_full = g.assistant_full_text.clone();
                    let full = Self::format_assistant_chat_text(&raw_full, norm_mode);
                    let total_ms = max_duration_ms.or_else(|| {
                        g.response_started_at
                            .map(|t| t.elapsed().as_secs_f64() * 1000.0)
                    });
                    if !should_speak {
                        g.current_turn_speak = true;
                        g.response_started_at = None;
                        self.transition_locked(&mut g, FsmState::Idle, None);
                    }
                    (full, total_ms, g.state == FsmState::Idle)
                };

                self.state_store.clear_active_turn();

                if !full_text.is_empty() {
                    let asst_msg_id = crate::state::new_message_id();
                    let asst_now_ms = chrono::Utc::now().timestamp_millis();
                    let db_turn_key = format!("narr-{epoch}");

                    if let Some(db) = self.db() {
                        if let Some(db_thread) = self.ensure_active_db_thread().await {
                            let latency_json = latency_ms.map(|ms| {
                                serde_json::json!({ "total_ms": (ms * 10.0).round() / 10.0 })
                                    .to_string()
                            });
                            let msg = NewMessage {
                                id: asst_msg_id.clone(),
                                thread_id: db_thread.id.clone(),
                                turn_id: Some(db_turn_key.clone()),
                                role: "assistant".to_string(),
                                kind: Some("chat".to_string()),
                                channel: Some(turn_channel.to_string()),
                                content: full_text.clone(),
                                reasoning_summary: worker_reasoning.clone(),
                                choices_json: None,
                                task_ref_json: None,
                                interrupted: false,
                                latency_json,
                                created_at_ms: asst_now_ms,
                                consolidate_eligible,
                            };
                            let bump = ThreadCounterBump {
                                dialogue_turns_delta: 0,
                                turns_since_compact_delta: 0,
                                transcript_chars_delta: full_text.chars().count() as u64,
                                last_user_turn_at_ms: Some(asst_now_ms),
                                fallback_title: None,
                            };
                            match db.insert_message(msg, Some(bump)).await {
                                Ok(seq) => {
                                    Self::persist_worker_steps_to_db(
                                        &db,
                                        &db_thread.id,
                                        &db_turn_key,
                                        seq,
                                        &primary_task_id,
                                        &merged_steps,
                                    )
                                    .await;
                                    if let Ok(Some(fresh)) = db.get_thread(&db_thread.id).await {
                                        self.inner.lock().await.active_thread = Some(fresh);
                                    }
                                }
                                Err(err) => {
                                    warn!("Failed to persist narrated assistant message: {err}");
                                }
                            }
                        }
                    }

                    self.state_store.add_assistant_transcript_with_meta(
                        Some(asst_msg_id),
                        Some(asst_now_ms),
                        &full_text,
                        latency_ms,
                        Some(db_turn_key),
                        worker_reasoning,
                        merged_steps,
                        None,
                    );
                }

                if schedule_maintenance && self.state() == FsmState::Idle {
                    self.sync_background_work_led().await;
                    if self.is_web_live_active().await {
                        tokio::spawn(Arc::clone(self).resume_web_live_listening());
                    } else if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade)
                    {
                        this.schedule_idle_coordinator().await;
                        this.after_return_to_idle_realtime().await;
                    }
                }
                true
            }
            Err(err) => {
                warn!(
                    task_id = %primary_task_id,
                    "VoiceFront narration failed ({err}); using safe Russian fallback phrase"
                );
                let is_current = {
                    let g = self.inner.lock().await;
                    g.turn_seq == epoch
                };
                if !is_current {
                    return false;
                }
                self.abort_active_response(false, false).await;
                self.return_to_idle().await;
                // Never speak raw brain summary/question verbatim via TTS on narration failure.
                let fallback = Self::safe_narration_fallback_phrase(&items, is_ask_user);
                if !fallback.is_empty() {
                    let mut ask_followup_epoch: Option<(u64, bool)> = None;
                    if should_speak {
                        if is_ask_user && eff_target == ResponseAudioTarget::Station {
                            // Enter Speaking before speak_one_shot_for_target so it does not call
                            // return_to_idle() -> send_run_end() and kill the FollowUp mic it just opened.
                            let setup = {
                                let mut g = self.inner.lock().await;
                                if g.state != FsmState::Idle {
                                    None
                                } else {
                                    let allow_followup = g.policy.mode != DialogueMode::Off;
                                    let ep = self.bump_turn_seq_locked(&mut g);
                                    g.turn_audio_target = eff_target;
                                    g.current_user_act =
                                        UserDialogueAct::ConversationalOrConfirmation;
                                    g.current_is_local_command = false;
                                    g.current_llm_directive = Some(LlmDirective::Ask);
                                    g.assistant_full_text = fallback.clone();
                                    self.transition_locked(&mut g, FsmState::Speaking, None);
                                    Some((ep, allow_followup))
                                }
                            };
                            let Some((fb_epoch, allow_followup)) = setup else {
                                return false;
                            };
                            self.set_ducking(true).await;
                            let spoken = self
                                .speak_one_shot_for_target(&fallback, allow_followup, eff_target)
                                .await;
                            if spoken {
                                ask_followup_epoch = Some((fb_epoch, allow_followup));
                            } else {
                                let still_ours = {
                                    let g = self.inner.lock().await;
                                    g.turn_seq == fb_epoch && g.state == FsmState::Speaking
                                };
                                if !still_ours {
                                    // Interrupted by barge-in; retry later without persisting duplicate.
                                    return false;
                                }
                                self.return_to_idle().await;
                            }
                        } else {
                            let spoken = self
                                .speak_one_shot_for_target(&fallback, false, eff_target)
                                .await;
                            if !spoken && !self.can_deliver_background_notification() {
                                return false;
                            }
                        }
                    }

                    let msg_id = crate::state::new_message_id();
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    self.state_store.add_assistant_transcript_with_meta(
                        Some(msg_id.clone()),
                        Some(now_ms),
                        &fallback,
                        max_duration_ms,
                        Some(format!("narr-fallback-{epoch}")),
                        worker_reasoning.clone(),
                        merged_steps.clone(),
                        None,
                    );
                    if let Some(db) = self.db() {
                        if let Some(db_thread) = self.ensure_active_db_thread().await {
                            let msg = NewMessage {
                                id: msg_id,
                                thread_id: db_thread.id.clone(),
                                turn_id: Some(format!("narr-fallback-{epoch}")),
                                role: "assistant".to_string(),
                                kind: Some("chat".to_string()),
                                channel: Some(turn_channel.to_string()),
                                content: fallback.clone(),
                                reasoning_summary: worker_reasoning,
                                choices_json: None,
                                task_ref_json: None,
                                interrupted: false,
                                latency_json: None,
                                created_at_ms: now_ms,
                                consolidate_eligible,
                            };
                            if let Ok(seq) = db.insert_message(msg, None).await {
                                Self::persist_worker_steps_to_db(
                                    &db,
                                    &db_thread.id,
                                    &format!("narr-fallback-{epoch}"),
                                    seq,
                                    &primary_task_id,
                                    &merged_steps,
                                )
                                .await;
                            }
                        }
                    }
                    if let Some((fb_epoch, allow_followup)) = ask_followup_epoch {
                        self.handle_announcement_finished(allow_followup, Some(fb_epoch))
                            .await;
                    } else if self.state() == FsmState::Idle && self.is_web_live_active().await {
                        tokio::spawn(Arc::clone(self).resume_web_live_listening());
                    }
                } else if self.state() == FsmState::Idle && self.is_web_live_active().await {
                    tokio::spawn(Arc::clone(self).resume_web_live_listening());
                }
                true
            }
        }
    }

    async fn handle_opencode_turn_error(self: &Arc<Self>, epoch: u64, err_msg: &str) {
        let (is_current, was_silent_turn, turn_target, turn_channel, web_waiter) = {
            let mut g = self.inner.lock().await;
            let is_cur = g.turn_seq == epoch;
            let silent = !g.current_turn_speak;
            let target = g.turn_audio_target;
            let channel = g.current_turn_channel;
            let waiter = if is_cur { g.web_reply_waiter.take() } else { None };
            (is_cur, silent, target, channel, waiter)
        };
        if !is_current {
            info!("Ignoring error from stale turn epoch {epoch}: {err_msg}");
            return;
        }
        warn!("Failed to start OpenCode turn: {err_msg}");
        self.flush_deferred_station_stt_end().await;
        let err_snippet = truncate_utf8_bytes(err_msg.trim(), 240);
        let notice = if err_snippet.is_empty() {
            "Ошибка ответа модели. Попробуйте повторить запрос.".to_string()
        } else {
            format!("Ошибка ответа модели: {err_snippet}")
        };
        let err_msg_id = crate::state::new_message_id();
        let err_now_ms = chrono::Utc::now().timestamp_millis();
        self.state_store
            .add_system_notice_with_meta(Some(err_msg_id.clone()), Some(err_now_ms), notice.clone());
        self.record_non_dialogue_message_with_meta(
            Some(err_msg_id),
            Some(err_now_ms),
            "system",
            "system_notice",
            turn_channel,
            &notice,
            None,
        )
        .await;
        if let Some(tx) = web_waiter {
            let _ = tx.send(Err(err_msg.to_string()));
        }
        self.abort_active_response(false, false).await;
        if !was_silent_turn {
            let _ = self
                .speak_one_shot_for_target(
                    "Не удалось связаться с ядром OpenCode. Проверьте статус на панели.",
                    false,
                    turn_target,
                )
                .await;
        }
        self.return_to_idle().await;
        self.after_return_to_idle_realtime().await;
    }

    async fn on_opencode_disconnected(&self, reason: &str) {
        let (should_abort, pending_approval_id) = {
            let mut g = self.inner.lock().await;
            Self::cancel_voice_thread_maintenance_locked(&mut g);
            g.voice_thread_id = None;
            g.voice_thread_meta = None;
            g.voice_thread_settings = None;
            g.voice_thread_compacting = false;
            g.voice_thread_compact_turn_pending = false;
            g.voice_thread_compact_started_at = None;
            g.active_opencode_turn_epoch = None;
            g.active_opencode_seen_ids.clear();
            let approval_id = if g.state == FsmState::AwaitingApproval {
                g.active_approval_id.clone()
            } else {
                None
            };
            let active_turn = matches!(g.state, FsmState::Thinking | FsmState::Speaking)
                || g.phrase_tx.is_some()
                || g.active_turn_id.is_some();
            if let Some(tx) = g.phrase_tx.take() {
                let _ = tx.send(None);
            }
            (active_turn, approval_id)
        };

        if let Some(aid) = pending_approval_id {
            warn!("OpenCode disconnected during AwaitingApproval ({reason}); cancelling approval {aid}");
            self.state_store
                .resolve_approval(&aid, false, "opencode_disconnected", false);
        }

        if should_abort {
            warn!("OpenCode disconnected during active turn ({reason}); aborting and returning to IDLE");
            self.abort_active_response(false, true).await;
            self.return_to_idle().await;
        }
        if self.inner.lock().await.realtime_session.is_some() {
            self.shutdown_realtime_inner(
                Some(("error", "opencode_disconnected")),
                true,
                true,
                true,
            )
            .await;
        }
    }

    // --- OpenCode streaming callbacks ---

    async fn on_opencode_turn_started(&self, thread_id: &str, turn_id: Option<&str>) {
        let tid = {
            let g = self.inner.lock().await;
            if g.voice_thread_id.as_deref() != Some(thread_id) {
                return;
            }
            if Self::is_realtime_handling_opencode_locked(&g) {
                return;
            }
            if !matches!(g.state, FsmState::Thinking | FsmState::Speaking) {
                return;
            }
            turn_id
                .map(str::to_string)
                .or_else(|| g.active_turn_id.clone())
                .unwrap_or_else(|| format!("turn-{}", unix_ms_now()))
        };
        let should_init = self.state_store.active_turn_snapshot().is_none();
        if should_init {
            self.state_store.set_active_turn(Some(ActiveTurnSnapshot {
                turn_id: tid,
                phase: "thinking".to_string(),
                started_at: unix_ms_now(),
                reasoning_text: String::new(),
                steps: Vec::new(),
                partial_reply: String::new(),
            }));
        }
    }

    async fn on_opencode_item_started(&self, thread_id: &str, turn_id: Option<&str>, item: &Value) {
        let rt_turn_id = {
            let mut g = self.inner.lock().await;
            if g.voice_thread_id.as_deref() != Some(thread_id) {
                return;
            }
            if Self::is_realtime_handling_opencode_locked(&g) {
                if !(g.realtime_turn_active
                    || g.realtime_response_started
                    || g.realtime_delegation_in_flight)
                {
                    return;
                }
                Some(format!("rt-turn-{}", g.turn_seq))
            } else {
                if !matches!(g.state, FsmState::Thinking | FsmState::Speaking) {
                    return;
                }
                if !g.accepts_opencode_turn_event(turn_id) {
                    return;
                }
                None
            }
        };
        let Some(info) = describe_started_item(item) else {
            return;
        };
        if let Some(tid) = rt_turn_id {
            self.state_store.ensure_active_turn(&tid, "thinking");
        }
        self.state_store.update_active_turn(|t| {
            t.phase = match info.kind {
                ThinkingStepKind::Reasoning => {
                    if t.phase == "responding" {
                        t.phase.clone()
                    } else {
                        "thinking".to_string()
                    }
                }
                ThinkingStepKind::Tool | ThinkingStepKind::Command => "calling_tool".to_string(),
                ThinkingStepKind::Approval => "waiting_approval".to_string(),
            };
            let step_id = if info.item_id.is_empty() {
                format!("step-{}", t.steps.len() + 1)
            } else {
                info.item_id
            };
            if !t.steps.iter().any(|s| s.id == step_id) {
                t.steps.push(ThinkingStep {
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
                });
            }
        });
    }

    async fn on_opencode_reasoning_delta(&self, thread_id: &str, turn_id: Option<&str>, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let rt_turn_id = {
            let mut g = self.inner.lock().await;
            if g.voice_thread_id.as_deref() != Some(thread_id) {
                return;
            }
            if Self::is_realtime_handling_opencode_locked(&g) {
                if !(g.realtime_turn_active
                    || g.realtime_response_started
                    || g.realtime_delegation_in_flight)
                {
                    return;
                }
                Some(format!("rt-turn-{}", g.turn_seq))
            } else {
                if !matches!(g.state, FsmState::Thinking | FsmState::Speaking) {
                    return;
                }
                if !g.accepts_opencode_turn_event(turn_id) {
                    return;
                }
                None
            }
        };
        if let Some(tid) = rt_turn_id {
            self.state_store.ensure_active_turn(&tid, "thinking");
        }
        self.state_store.update_active_turn(|t| {
            if t.phase != "waiting_approval" && t.phase != "responding" {
                t.phase = "thinking".to_string();
            }
            t.reasoning_text.push_str(delta);
            if !t
                .steps
                .iter()
                .any(|s| s.kind == ThinkingStepKind::Reasoning && s.status == ThinkingStepStatus::Running)
            {
                t.steps.push(ThinkingStep {
                    id: format!("reasoning-{}", t.steps.len() + 1),
                    kind: ThinkingStepKind::Reasoning,
                    label: "Обдумывание".to_string(),
                    detail: None,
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
            }
        });
    }

    async fn on_opencode_delta(&self, thread_id: &str, turn_id: Option<&str>, delta: &str) {
        let mut g = self.inner.lock().await;
        if g.voice_thread_id.as_deref() != Some(thread_id) {
            return;
        }
        if Self::is_realtime_handling_opencode_locked(&g) {
            g.realtime_delegation_in_flight = true;
            if g.realtime_response_started || g.state == FsmState::Speaking {
                g.realtime_filler_turn = true;
            }
            if g.pending_delegation_user.is_none() && !g.realtime_user_transcript.trim().is_empty()
            {
                g.pending_delegation_user = Some(PendingDelegationTurn {
                    user_text: g.realtime_user_transcript.trim().to_string(),
                    turn_id: format!("rt-turn-{}", g.turn_seq),
                    user_created_at_ms: g
                        .realtime_user_ts_ms
                        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis()),
                    user_msg_id: g.realtime_user_msg_id.clone(),
                });
            }
            g.realtime_delegation_started_at
                .get_or_insert_with(Instant::now);
            g.realtime_turn_delegated = true;
            g.realtime_proactive_allowed_until = Some(
                Instant::now() + Duration::from_secs(REALTIME_PROACTIVE_POST_DELEGATION_WINDOW_SEC),
            );
            return;
        }
        if !matches!(g.state, FsmState::Thinking | FsmState::Speaking) {
            return;
        }
        if !g.accepts_opencode_turn_event(turn_id) {
            return;
        }

        let mut flush_stt_end = false;
        if !g.first_token_seen {
            g.first_token_seen = true;
            flush_stt_end = g.station_stt_deferred_pending;
            if let Some(started) = g.llm_started_at {
                let llm_ms = started.elapsed().as_secs_f64() * 1000.0;
                g.current_turn_llm_ms = Some(llm_ms);
                self.state_store.set_turn_latencies(
                    g.current_turn_stt_ms,
                    Some(llm_ms),
                    None,
                    None,
                );
            }
        }

        let clean_delta = g.directive_filter.push(delta);
        if let Some(dir) = g.directive_filter.directive() {
            g.current_llm_directive = Some(dir);
        }
        let clean_delta = g.choice_filter.push(&clean_delta);
        if clean_delta.is_empty() {
            drop(g);
            if flush_stt_end {
                self.flush_deferred_station_stt_end().await;
            }
            return;
        }

        if !g.current_item_has_deltas {
            if !g.assistant_full_text.is_empty()
                && !g.assistant_full_text.ends_with(char::is_whitespace)
                && !clean_delta.starts_with(char::is_whitespace)
            {
                g.assistant_full_text.push(' ');
            }
            g.current_item_has_deltas = true;
        }
        g.assistant_full_text.push_str(&clean_delta);
        drop(g);
        if flush_stt_end {
            self.flush_deferred_station_stt_end().await;
        }
        self.state_store.update_active_turn(|t| {
            t.phase = "responding".to_string();
            t.partial_reply.push_str(&clean_delta);
            let now = unix_ms_now();
            for step in &mut t.steps {
                if step.kind == ThinkingStepKind::Reasoning
                    && step.status == ThinkingStepStatus::Running
                {
                    step.status = ThinkingStepStatus::Completed;
                    step.finished_at = Some(now);
                    step.duration_ms = Some(now.saturating_sub(step.started_at));
                }
            }
        });
        let mut g = self.inner.lock().await;
        let phrases = g.chunker.feed_chunks(&clean_delta);
        if let Some(tx) = &g.phrase_tx {
            for p in phrases {
                let _ = tx.send(Some(p));
            }
        }
    }

    async fn on_opencode_agent_choices(
        &self,
        thread_id: &str,
        turn_id: Option<&str>,
        choices: TranscriptChoices,
    ) {
        let mut g = self.inner.lock().await;
        if g.voice_thread_id.as_deref() != Some(thread_id) {
            return;
        }
        if !matches!(g.state, FsmState::Thinking | FsmState::Speaking) {
            return;
        }
        if !g.accepts_opencode_turn_event(turn_id) {
            return;
        }
        g.current_turn_native_choices = Some(choices);
    }

    async fn on_opencode_agent_message_completed(
        &self,
        thread_id: &str,
        turn_id: Option<&str>,
        text: Option<&str>,
    ) {
        let mut g = self.inner.lock().await;
        if g.voice_thread_id.as_deref() != Some(thread_id) {
            return;
        }
        if Self::is_realtime_handling_opencode_locked(&g) {
            return;
        }
        if !matches!(g.state, FsmState::Thinking | FsmState::Speaking) {
            return;
        }
        if !g.accepts_opencode_turn_event(turn_id) {
            return;
        }

        let mut flush_stt_end = false;
        if !g.current_item_has_deltas {
            if let Some(full_item) = text {
                if !full_item.is_empty() {
                    if !g.first_token_seen {
                        g.first_token_seen = true;
                        flush_stt_end = g.station_stt_deferred_pending;
                        if let Some(started) = g.llm_started_at {
                            let llm_ms = started.elapsed().as_secs_f64() * 1000.0;
                            g.current_turn_llm_ms = Some(llm_ms);
                            self.state_store.set_turn_latencies(
                                g.current_turn_stt_ms,
                                Some(llm_ms),
                                None,
                                None,
                            );
                        }
                    }
                    let mut clean_item = g.directive_filter.push(full_item);
                    clean_item.push_str(&g.directive_filter.finish());
                    if let Some(dir) = g.directive_filter.directive() {
                        g.current_llm_directive = Some(dir);
                    }
                    let mut clean_item = g.choice_filter.push(&clean_item);
                    clean_item.push_str(&g.choice_filter.finish());
                    if !clean_item.is_empty() {
                        if !g.assistant_full_text.is_empty()
                            && !g.assistant_full_text.ends_with(char::is_whitespace)
                            && !clean_item.starts_with(char::is_whitespace)
                        {
                            g.assistant_full_text.push(' ');
                        }
                        g.assistant_full_text.push_str(&clean_item);
                        let phrases = g.chunker.feed_chunks(&clean_item);
                        if let Some(tx) = &g.phrase_tx {
                            for p in phrases {
                                let _ = tx.send(Some(p));
                            }
                        }
                    }
                }
            }
        } else {
            let rem = g.directive_filter.finish();
            if let Some(dir) = g.directive_filter.directive() {
                g.current_llm_directive = Some(dir);
            }
            let mut rem = g.choice_filter.push(&rem);
            rem.push_str(&g.choice_filter.finish());
            if !rem.is_empty() {
                g.assistant_full_text.push_str(&rem);
                let phrases = g.chunker.feed_chunks(&rem);
                if let Some(tx) = &g.phrase_tx {
                    for p in phrases {
                        let _ = tx.send(Some(p));
                    }
                }
            }
        }

        let flushed = g.chunker.flush_chunks();
        if let Some(tx) = &g.phrase_tx {
            for p in flushed {
                let _ = tx.send(Some(p));
            }
        }
        g.current_item_has_deltas = false;
        drop(g);
        if flush_stt_end {
            self.flush_deferred_station_stt_end().await;
        }
    }

    async fn on_opencode_tool_progress(&self, thread_id: &str, _turn_id: Option<&str>, label: &str) {
        let should_log = {
            let mut g = self.inner.lock().await;
            if g.voice_thread_id.as_deref() != Some(thread_id) {
                false
            } else if Self::is_realtime_handling_opencode_locked(&g) {
                g.realtime_delegation_in_flight = true;
                if g.realtime_response_started || g.state == FsmState::Speaking {
                    g.realtime_filler_turn = true;
                }
                if g.pending_delegation_user.is_none()
                    && !g.realtime_user_transcript.trim().is_empty()
                {
                    g.pending_delegation_user = Some(PendingDelegationTurn {
                        user_text: g.realtime_user_transcript.trim().to_string(),
                        turn_id: format!("rt-turn-{}", g.turn_seq),
                        user_created_at_ms: g
                            .realtime_user_ts_ms
                            .unwrap_or_else(|| chrono::Utc::now().timestamp_millis()),
                        user_msg_id: g.realtime_user_msg_id.clone(),
                    });
                }
                g.realtime_delegation_started_at
                    .get_or_insert_with(Instant::now);
                g.realtime_turn_delegated = true;
                g.realtime_proactive_allowed_until = Some(
                    Instant::now()
                        + Duration::from_secs(REALTIME_PROACTIVE_POST_DELEGATION_WINDOW_SEC),
                );
                true
            } else {
                g.state == FsmState::Thinking
            }
        };
        if should_log {
            if self.state_store.active_turn_snapshot().is_some() {
                self.state_store.update_active_turn(|t| {
                    t.phase = "calling_tool".to_string();
                    if let Some(step) = t.steps.iter_mut().rev().find(|s| {
                        matches!(s.kind, ThinkingStepKind::Tool | ThinkingStepKind::Command)
                            && s.status == ThinkingStepStatus::Running
                    }) {
                        if step.detail.is_none() {
                            step.detail = Some(label.to_string());
                        }
                    } else {
                        t.steps.push(ThinkingStep {
                            id: format!("tool-{}", t.steps.len() + 1),
                            kind: ThinkingStepKind::Tool,
                            label: label.to_string(),
                            detail: None,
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
                    }
                });
            } else {
                self.state_store
                    .add_transcript("system", format!("Инструмент: {label}"), None);
            }
        }
    }

    async fn on_opencode_reasoning_completed(
        &self,
        thread_id: &str,
        turn_id: Option<&str>,
        summary: &str,
    ) {
        let trimmed = summary.trim();
        if trimmed.is_empty() {
            return;
        }
        {
            let mut g = self.inner.lock().await;
            if g.voice_thread_id.as_deref() != Some(thread_id) {
                return;
            }
            if !Self::is_realtime_handling_opencode_locked(&g) {
                if !matches!(g.state, FsmState::Thinking | FsmState::Speaking) {
                    return;
                }
                if !g.accepts_opencode_turn_event(turn_id) {
                    return;
                }
            }
            g.current_turn_reasoning.push(trimmed.to_string());
        }
        self.state_store.update_active_turn(|t| {
            let now = unix_ms_now();
            if let Some(step) = t.steps.iter_mut().rev().find(|s| {
                s.kind == ThinkingStepKind::Reasoning && s.status == ThinkingStepStatus::Running
            }) {
                step.status = ThinkingStepStatus::Completed;
                step.finished_at = Some(now);
                step.duration_ms = Some(now.saturating_sub(step.started_at));
            }
            if t.reasoning_text.is_empty() {
                t.reasoning_text = trimmed.to_string();
            }
        });
    }

    async fn on_opencode_tool_completed(
        &self,
        thread_id: &str,
        turn_id: Option<&str>,
        name: &str,
        summary: &str,
    ) {
        {
            let mut g = self.inner.lock().await;
            if g.voice_thread_id.as_deref() != Some(thread_id) {
                return;
            }
            if !Self::is_realtime_handling_opencode_locked(&g) {
                if !matches!(g.state, FsmState::Thinking | FsmState::Speaking) {
                    return;
                }
                if !g.accepts_opencode_turn_event(turn_id) {
                    return;
                }
            } else {
                g.realtime_turn_delegated = true;
            }
            g.current_turn_tools.push(ToolCallSummary {
                name: name.to_string(),
                summary: summary.to_string(),
            });
        }
        let is_failed = summary.starts_with("failed");
        self.state_store.update_active_turn(|t| {
            complete_thinking_step(&mut t.steps, name, summary, is_failed);
            if t.phase == "calling_tool" {
                t.phase = "thinking".to_string();
            }
        });
    }

    async fn on_opencode_tool_call_event(
        &self,
        thread_id: &str,
        turn_id: Option<&str>,
        ev: ToolCallEvent,
    ) {
        let resolved_turn_id = {
            let mut g = self.inner.lock().await;
            if g.voice_thread_id.as_deref() != Some(thread_id) {
                return;
            }
            if Self::is_realtime_handling_opencode_locked(&g) {
                g.realtime_turn_delegated = true;
                if g.pending_delegation_user.is_none()
                    && !g.realtime_user_transcript.trim().is_empty()
                {
                    g.pending_delegation_user = Some(PendingDelegationTurn {
                        user_text: g.realtime_user_transcript.trim().to_string(),
                        turn_id: format!("rt-turn-{}", g.turn_seq),
                        user_created_at_ms: g
                            .realtime_user_ts_ms
                            .unwrap_or_else(|| chrono::Utc::now().timestamp_millis()),
                        user_msg_id: g.realtime_user_msg_id.clone(),
                    });
                }
                g.pending_delegation_user
                    .as_ref()
                    .map(|p| p.turn_id.clone())
                    .unwrap_or_else(|| format!("rt-turn-{}", g.turn_seq))
            } else {
                if !matches!(
                    g.state,
                    FsmState::Thinking | FsmState::Speaking | FsmState::AwaitingApproval
                ) {
                    return;
                }
                if !g.accepts_opencode_turn_event(turn_id) {
                    return;
                }
                // Bind tool calls to the active turn epoch so multi-step assistant messageIDs
                // always attach to the final assistant message in SQLite.
                format!("turn-{}", g.turn_seq)
            }
        };

        // Mirror args_json and result_preview onto live ActiveTurn ThinkingStep so ConsoleView
        // renders full tool arguments and output previews before DB reload.
        if self.state_store.active_turn_snapshot().is_some() {
            let call_id = ev.call_id.clone();
            let ev_name = ev.name.clone();
            let ev_args = ev.args_json.clone();
            let ev_res = ev.result_preview.clone();
            self.state_store.update_active_turn(|t| {
                let idx = (!call_id.is_empty())
                    .then(|| t.steps.iter().rposition(|s| s.id == call_id))
                    .flatten()
                    .or_else(|| t.steps.iter().rposition(|s| s.label == ev_name));
                if let Some(i) = idx {
                    let step = &mut t.steps[i];
                    if ev_args.is_some() {
                        step.args_json = ev_args;
                    }
                    if ev_res.is_some() {
                        step.result_preview = ev_res;
                    }
                }
            });
        }

        if self.db().is_some() {
            self.persist_tool_call_event_to_db(resolved_turn_id, ev)
                .await;
        }
    }

    async fn on_opencode_turn_completed(&self, thread_id: &str, turn_id: Option<&str>, _params: &Value) {
        let now_sec = chrono::Utc::now().timestamp();
        let norm_mode = self.tts_normalization_mode().await;
        let has_db = self.db().is_some();
        let (transcript_info, rec_to_save, schedule_maintenance) = {
            let mut g = self.inner.lock().await;
            if g.voice_thread_id.as_deref() != Some(thread_id) {
                return;
            }
            if (g.voice_thread_compacting || g.voice_thread_compact_turn_pending)
                && g.state == FsmState::Idle
                && g.active_turn_id.is_none()
                && !g.realtime_delegation_in_flight
            {
                let was_compacting = g.voice_thread_compacting;
                g.voice_thread_compact_turn_pending = false;
                drop(g);
                if was_compacting {
                    self.record_voice_thread_compacted(thread_id).await;
                } else if self.state() == FsmState::Idle {
                    if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade) {
                        this.schedule_idle_coordinator().await;
                    }
                }
                return;
            }
            if Self::is_realtime_handling_opencode_locked(&g) {
                let delegation_ms = g
                    .realtime_delegation_started_at
                    .take()
                    .map(|t| t.elapsed().as_secs_f64() * 1000.0);
                g.realtime_delegation_in_flight = false;
                g.realtime_active_delegation_ids.clear();
                g.realtime_delegation_completed_at = Some(Instant::now());
                g.current_turn_delegation_ms = delegation_ms;
                g.realtime_turn_delegated = true;
                g.realtime_proactive_allowed_until = Some(
                    Instant::now()
                        + Duration::from_secs(REALTIME_PROACTIVE_POST_DELEGATION_WINDOW_SEC),
                );
                // Bug M4: when SQLite is enabled, delegated turns are counted ONCE when Realtime's
                // final post-delegation AssistantTurnDone persists the coherent Q&A pair.
                let rec = if !has_db {
                    let meta = g
                        .voice_thread_meta
                        .get_or_insert_with(|| VoiceThreadRecord::new(thread_id, now_sec));
                    meta.turn_count = meta.turn_count.saturating_add(1);
                    meta.turns_since_compact = meta.turns_since_compact.saturating_add(1);
                    Some(meta.clone())
                } else {
                    None
                };
                drop(g);
                if let Some(dms) = delegation_ms {
                    info!(
                        thread_id = %thread_id,
                        delegation_ms = (dms * 10.0).round() / 10.0,
                        "Realtime WS delegation turn completed"
                    );
                    self.state_store.record_delegation_latency(dms);
                }
                if let Some(rec) = rec {
                    self.persist_voice_thread_record(&rec).await;
                }
                self.state_store.update_active_turn(|t| {
                    let now = unix_ms_now();
                    for step in &mut t.steps {
                        if step.status == ThinkingStepStatus::Running {
                            step.status = ThinkingStepStatus::Completed;
                            step.finished_at = Some(now);
                            step.duration_ms = Some(now.saturating_sub(step.started_at));
                        }
                    }
                    if t.phase == "calling_tool" {
                        t.phase = "thinking".to_string();
                    }
                });
                return;
            }
            if g.state == FsmState::Idle && g.active_turn_id.is_none() {
                // Background turn on the voice thread after realtime/stop (e.g. transcript_tail_flush).
                let meta = g
                    .voice_thread_meta
                    .get_or_insert_with(|| VoiceThreadRecord::new(thread_id, now_sec));
                meta.turn_count = meta.turn_count.saturating_add(1);
                meta.turns_since_compact = meta.turns_since_compact.saturating_add(1);
                let rec = meta.clone();
                drop(g);
                self.persist_voice_thread_record(&rec).await;
                if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade) {
                    this.schedule_idle_coordinator().await;
                }
                return;
            }
            if !g.accepts_opencode_turn_event(turn_id) {
                return;
            }
            let turn_channel = g.current_turn_channel;
            let turn_epoch = g.turn_seq;
            g.turn_completed = true;
            g.active_opencode_turn_epoch = None;
            g.active_opencode_seen_ids.clear();
            g.active_turn_id = None;
            abort_join_handle_if_not_current(g.turn_guard_task.take());
            self.state_store.set_fsm_state(g.state.as_str(), Some(None));
            let meta = g
                .voice_thread_meta
                .get_or_insert_with(|| VoiceThreadRecord::new(thread_id, now_sec));
            meta.turn_count = meta.turn_count.saturating_add(1);
            meta.turns_since_compact = meta.turns_since_compact.saturating_add(1);
            let rec = meta.clone();
            let rem = g.directive_filter.finish();
            if let Some(dir) = g.directive_filter.directive() {
                g.current_llm_directive = Some(dir);
            }
            let mut rem = g.choice_filter.push(&rem);
            rem.push_str(&g.choice_filter.finish());
            if !rem.is_empty() {
                g.assistant_full_text.push_str(&rem);
                let extra = g.chunker.feed_chunks(&rem);
                if let Some(tx) = &g.phrase_tx {
                    for p in extra {
                        let _ = tx.send(Some(p));
                    }
                }
            }
            let tails = g.chunker.flush_chunks();
            if let Some(tx) = g.phrase_tx.take() {
                for tail in tails {
                    let _ = tx.send(Some(tail));
                }
                let _ = tx.send(None);
            }
            g.current_item_has_deltas = false;
            let choices = g
                .current_turn_native_choices
                .take()
                .or_else(|| g.choice_filter.choices());
            let was_silent_turn = !g.current_turn_speak;
            let full = Self::format_assistant_chat_text(&g.assistant_full_text, norm_mode);
            let user_text = g.current_turn_user_text.take().unwrap_or_default();
            let reasoning = std::mem::take(&mut g.current_turn_reasoning);
            let tools = std::mem::take(&mut g.current_turn_tools);
            let total_ms = g
                .response_started_at
                .or(g.utterance_started_at)
                .map(|t| t.elapsed().as_secs_f64() * 1000.0);
            if was_silent_turn {
                g.current_turn_speak = true;
                g.response_started_at = None;
                g.utterance_started_at = None;
                if let Some(tx) = g.web_reply_waiter.take() {
                    let _ = tx.send(Ok(full.clone()));
                }
                self.transition_locked(&mut g, FsmState::Idle, None);
            }
            let info_opt = if full.is_empty() && choices.is_none() {
                None
            } else {
                Some((
                    full,
                    total_ms,
                    user_text,
                    reasoning,
                    tools,
                    choices,
                    turn_channel,
                    turn_epoch,
                ))
            };
            (info_opt, Some(rec), g.state == FsmState::Idle)
        };

        if let Some(rec) = rec_to_save {
            self.persist_voice_thread_record(&rec).await;
        }
        self.flush_deferred_station_stt_end().await;

        let active_turn_opt = self.state_store.active_turn_snapshot();
        self.state_store.clear_active_turn();

        if let Some((
            full_text,
            total_ms,
            user_text,
            reasoning,
            tools,
            choices,
            turn_channel,
            turn_epoch,
        )) = transcript_info
        {
            let now = unix_ms_now();
            let mut thinking: Vec<ThinkingStep> = active_turn_opt
                .as_ref()
                .map(|t| t.steps.clone())
                .unwrap_or_default();
            for step in &mut thinking {
                if step.status == ThinkingStepStatus::Running {
                    step.status = ThinkingStepStatus::Completed;
                    step.finished_at = Some(now);
                    step.duration_ms = Some(now.saturating_sub(step.started_at));
                }
            }
            let reasoning_summary = if !reasoning.is_empty() {
                Some(reasoning.join("\n\n"))
            } else {
                active_turn_opt
                    .as_ref()
                    .map(|t| t.reasoning_text.trim().to_string())
                    .filter(|s| !s.is_empty())
            };
            let resolved_turn_id = turn_id
                .map(str::to_string)
                .or_else(|| active_turn_opt.map(|t| t.turn_id));
            if let Some(ref ch) = choices {
                let opt_labels: Vec<String> =
                    ch.options.iter().map(|o| o.label.clone()).collect();
                self.notify_choice_to_phone(ch.question.as_deref(), opt_labels);
            }

            let asst_msg_id = crate::state::new_message_id();
            let asst_now_ms = chrono::Utc::now().timestamp_millis();

            if let Some(db) = self.db() {
                if let Some(db_thread) = self.ensure_active_db_thread().await {
                    let db_turn_key = resolved_turn_id
                        .clone()
                        .unwrap_or_else(|| format!("turn-{turn_epoch}"));
                    let choices_json = choices
                        .as_ref()
                        .and_then(|c| serde_json::to_string(c).ok());
                    let latency_json = total_ms
                        .map(|ms| serde_json::json!({ "total_ms": (ms * 10.0).round() / 10.0 }).to_string());
                    let msg = NewMessage {
                        id: asst_msg_id.clone(),
                        thread_id: db_thread.id.clone(),
                        turn_id: Some(db_turn_key.clone()),
                        role: "assistant".to_string(),
                        kind: Some("chat".to_string()),
                        channel: Some(turn_channel.to_string()),
                        content: full_text.clone(),
                        reasoning_summary: reasoning_summary.clone(),
                        choices_json,
                        task_ref_json: None,
                        interrupted: false,
                        latency_json,
                        created_at_ms: asst_now_ms,
                        consolidate_eligible: true,
                    };
                    let bump = ThreadCounterBump {
                        dialogue_turns_delta: 1,
                        turns_since_compact_delta: 1,
                        transcript_chars_delta: full_text.chars().count() as u64,
                        last_user_turn_at_ms: Some(asst_now_ms),
                        fallback_title: None,
                    };
                    match db.insert_message(msg, Some(bump)).await {
                        Ok(seq) => {
                            let _ = db
                                .attach_turn_tool_calls_to_message(&db_thread.id, &db_turn_key, seq)
                                .await;
                            let fallback_key = format!("turn-{turn_epoch}");
                            if fallback_key != db_turn_key {
                                let _ = db
                                    .attach_turn_tool_calls_to_message(
                                        &db_thread.id,
                                        &fallback_key,
                                        seq,
                                    )
                                    .await;
                            }
                            if let Ok(Some(fresh)) = db.get_thread(&db_thread.id).await {
                                self.inner.lock().await.active_thread = Some(fresh);
                            }
                        }
                        Err(err) => {
                            warn!("Failed to persist OpenCode assistant message to SQLite: {err}");
                        }
                    }
                }
            }

            self.state_store.add_assistant_transcript_with_meta(
                Some(asst_msg_id),
                Some(asst_now_ms),
                &full_text,
                total_ms,
                resolved_turn_id,
                reasoning_summary,
                thinking,
                choices,
            );
            self.archive_turn_if_enabled(HistoryTurnEntry::now(
                user_text,
                reasoning,
                tools,
                full_text,
            ))
            .await;
        }

        // Schedule Idle coordinator AFTER SQLite persist + counter bump + active_thread refresh
        // so Iteration 1 always evaluates the up-to-date dialogue_turns / last_user_turn_at_ms.
        if schedule_maintenance && self.state() == FsmState::Idle {
            if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade) {
                this.sync_background_work_led().await;
                this.schedule_idle_coordinator().await;
                this.after_return_to_idle_realtime().await;
            }
        }
    }

    // --- Streaming TTS pipeline ---

    async fn apply_local_tts_output_gain_smoothed(
        &self,
        tts_audio: &mut crate::ml_client::TtsAudio,
        prev_auto_gain: Option<&mut Option<f32>>,
    ) {
        let output_gain = self.realtime_output_gain().await;
        normalize_local_tts_pcm16_smoothed_in_place(
            &mut tts_audio.pcm16,
            output_gain,
            prev_auto_gain,
        );
    }

    async fn apply_local_tts_output_gain(&self, tts_audio: &mut crate::ml_client::TtsAudio) {
        self.apply_local_tts_output_gain_smoothed(tts_audio, None)
            .await;
    }

    async fn synthesize_with_metrics_smoothed(
        &self,
        phrase: &str,
        prev_auto_gain: Option<&mut Option<f32>>,
    ) -> anyhow::Result<crate::ml_client::TtsAudio> {
        let mut tts_audio = self.ml.tts_synthesize(phrase).await?;
        self.apply_local_tts_output_gain_smoothed(&mut tts_audio, prev_auto_gain)
            .await;
        info!(
            chunk_ms = format_args!("{:.1}", tts_audio.latency_ms),
            bytes = tts_audio.pcm16.len(),
            chars = phrase.chars().count(),
            engine = %tts_audio.engine,
            "TTS chunk synthesized"
        );
        let mut g = self.inner.lock().await;
        if !g.first_audio_seen {
            g.first_audio_seen = true;
            let total_ms = g
                .response_started_at
                .or(g.utterance_started_at)
                .map(|t| t.elapsed().as_secs_f64() * 1000.0)
                .unwrap_or(tts_audio.latency_ms);
            self.state_store.set_turn_latencies(
                g.current_turn_stt_ms,
                g.current_turn_llm_ms,
                Some(tts_audio.latency_ms),
                Some(total_ms),
            );
        } else {
            self.state_store
                .record_tts_chunk_latency(tts_audio.latency_ms);
        }
        Ok(tts_audio)
    }

    #[cfg(test)]
    async fn synthesize_with_metrics(
        &self,
        phrase: &str,
    ) -> anyhow::Result<crate::ml_client::TtsAudio> {
        self.synthesize_with_metrics_smoothed(phrase, None).await
    }

    async fn run_tts_pipeline(
        self: Arc<Self>,
        mut phrase_rx: mpsc::UnboundedReceiver<Option<SpeechChunk>>,
        epoch: u64,
    ) {
        let mut current_clip_id: Option<String> = None;
        let mut prev_auto_gain: Option<f32> = None;

        let target = self.inner.lock().await.turn_audio_target;
        if target == ResponseAudioTarget::None {
            let should_idle = {
                let g = self.inner.lock().await;
                g.turn_seq == epoch && matches!(g.state, FsmState::Thinking | FsmState::Speaking)
            };
            if should_idle {
                self.return_to_idle().await;
                self.after_return_to_idle_realtime().await;
            }
            return;
        }

        let use_streaming =
            self.streaming_single_http || matches!(target, ResponseAudioTarget::WebLive(_));
        if use_streaming {
            let mut clip_id_opt: Option<String> = None;
            let mut audio_suppressed = false;
            let mut pending_pause: Option<BoundaryKind> = None;
            while let Some(item) = phrase_rx.recv().await {
                let Some(chunk) = item else {
                    break;
                };
                if self.inner.lock().await.turn_seq != epoch {
                    break;
                }
                if audio_suppressed {
                    continue;
                }
                let tts_audio = match self
                    .synthesize_with_metrics_smoothed(&chunk.text, Some(&mut prev_auto_gain))
                    .await
                {
                    Ok(a) => a,
                    Err(err) => {
                        warn!("TTS synthesis failed in streaming pipeline: {err}");
                        self.recover_pipeline_error(current_clip_id.as_deref(), epoch)
                            .await;
                        return;
                    }
                };
                if self.inner.lock().await.turn_seq != epoch {
                    break;
                }
                if tts_audio.pcm16.is_empty() {
                    continue;
                }
                if clip_id_opt.is_none() {
                    self.flush_deferred_station_stt_end().await;
                    self.wait_for_hold_cue_clear(epoch).await;
                    if self.inner.lock().await.turn_seq != epoch {
                        break;
                    }
                    let Some((cid, url, web_done_rx)) = self
                        .publish_stream_start_for_target(tts_audio.sample_rate, target)
                        .await
                    else {
                        audio_suppressed = true;
                        continue;
                    };
                    clip_id_opt = Some(cid.clone());
                    current_clip_id = Some(cid.clone());
                    let expect_follow_up = {
                        let mut g = self.inner.lock().await;
                        if g.turn_seq != epoch {
                            drop(g);
                            self.publish_stream_abort(&cid).await;
                            return;
                        }
                        g.active_clip_id = Some(cid.clone());
                        self.transition_locked(&mut g, FsmState::Speaking, None);
                        if g.post_delegation_followup
                            && g.turn_audio_target == ResponseAudioTarget::Station
                            && g.policy.mode != DialogueMode::Off
                            && !self.state_store.is_station_media_audible()
                        {
                            true
                        } else {
                            g.policy
                                .decide_pre_announce(
                                    g.current_user_act,
                                    g.current_llm_directive,
                                    &g.assistant_full_text,
                                    &g.session_state,
                                    g.current_is_local_command,
                                )
                                .should_continue
                        }
                    };
                    let this = Arc::clone(&self);
                    let p_clone = chunk.text.clone();
                    let handle = tokio::spawn(async move {
                        this.dispatch_announce(&url, &p_clone, expect_follow_up, epoch, web_done_rx)
                            .await;
                    });
                    self.inner.lock().await.announce_task = Some(handle);
                }
                if let Some(cid) = clip_id_opt.as_deref() {
                    if let Some(prev_boundary) = pending_pause.take() {
                        let silence_bytes =
                            prev_boundary.silence_pcm16_bytes(tts_audio.sample_rate);
                        if silence_bytes > 0 {
                            self.publish_stream_chunk(cid, vec![0u8; silence_bytes])
                                .await;
                        }
                    }
                    self.publish_stream_chunk(cid, tts_audio.pcm16).await;
                    pending_pause = Some(chunk.boundary);
                }
            }

            if let Some(cid) = clip_id_opt {
                if self.inner.lock().await.turn_seq == epoch {
                    self.publish_stream_finish(&cid).await;
                    let ann_task = self.inner.lock().await.announce_task.take();
                    if let Some(h) = ann_task {
                        let _ = h.await;
                    }
                } else {
                    self.publish_stream_abort(&cid).await;
                }
            } else {
                let should_idle = {
                    let g = self.inner.lock().await;
                    g.turn_seq == epoch
                        && matches!(g.state, FsmState::Thinking | FsmState::Speaking)
                };
                if should_idle {
                    self.return_to_idle().await;
                    self.after_return_to_idle_realtime().await;
                }
            }
        } else {
            // Sequential finite WAV fallback with 1-item lookahead
            let Some(Some(mut current_chunk)) = phrase_rx.recv().await else {
                let should_idle = {
                    let g = self.inner.lock().await;
                    g.turn_seq == epoch
                        && matches!(g.state, FsmState::Thinking | FsmState::Speaking)
                };
                if should_idle {
                    self.return_to_idle().await;
                    self.after_return_to_idle_realtime().await;
                }
                return;
            };

            loop {
                if self.inner.lock().await.turn_seq != epoch {
                    break;
                }
                let tts_audio = match self
                    .synthesize_with_metrics_smoothed(&current_chunk.text, Some(&mut prev_auto_gain))
                    .await
                {
                    Ok(a) => a,
                    Err(err) => {
                        warn!("TTS synthesis failed in sequential pipeline: {err}");
                        self.recover_pipeline_error(current_clip_id.as_deref(), epoch)
                            .await;
                        return;
                    }
                };
                let next_chunk = phrase_rx.recv().await.flatten();
                let is_last = next_chunk.is_none();

                if current_clip_id.is_none() {
                    self.flush_deferred_station_stt_end().await;
                    self.wait_for_hold_cue_clear(epoch).await;
                    if self.inner.lock().await.turn_seq != epoch {
                        break;
                    }
                }

                let (seq_id, url) = self
                    .audio_publisher
                    .create_static_wav_clip(&tts_audio.pcm16, tts_audio.sample_rate);
                current_clip_id = Some(seq_id.clone());
                let expect_follow_up = {
                    let mut g = self.inner.lock().await;
                    if g.turn_seq != epoch {
                        return;
                    }
                    g.active_clip_id = Some(seq_id.clone());
                    self.transition_locked(&mut g, FsmState::Speaking, None);
                    is_last
                        && if g.post_delegation_followup
                            && g.turn_audio_target == ResponseAudioTarget::Station
                            && g.policy.mode != DialogueMode::Off
                            && !self.state_store.is_station_media_audible()
                        {
                            true
                        } else {
                            g.policy
                                .decide_pre_announce(
                                    g.current_user_act,
                                    g.current_llm_directive,
                                    &g.assistant_full_text,
                                    &g.session_state,
                                    g.current_is_local_command,
                                )
                                .should_continue
                        }
                };
                if expect_follow_up {
                    self.station.set_wake_sound(false).await;
                }
                let _ = self
                    .station
                    .announce(
                        &url,
                        &current_chunk.text,
                        expect_follow_up,
                        Duration::from_secs(60),
                    )
                    .await;
                if is_last {
                    self.handle_announcement_finished(expect_follow_up, Some(epoch))
                        .await;
                    break;
                }
                if let Some(nc) = next_chunk {
                    current_chunk = nc;
                } else {
                    break;
                }
            }
        }

        let mut g = self.inner.lock().await;
        if current_clip_id.is_none() || g.active_clip_id == current_clip_id {
            g.active_clip_id = None;
        }
    }

    async fn recover_pipeline_error(self: &Arc<Self>, clip_id: Option<&str>, epoch: u64) {
        if let Some(cid) = clip_id {
            self.publish_stream_abort(cid).await;
        }
        let ann = self.inner.lock().await.announce_task.take();
        abort_and_await_if_not_current(ann).await;
        let should_idle = {
            let g = self.inner.lock().await;
            g.turn_seq == epoch && matches!(g.state, FsmState::Thinking | FsmState::Speaking)
        };
        if should_idle {
            self.return_to_idle().await;
            self.after_return_to_idle_realtime().await;
        }
    }

    async fn dispatch_announce(
        self: &Arc<Self>,
        url: &str,
        text: &str,
        start_conversation: bool,
        epoch: u64,
        web_done_rx: Option<tokio::sync::oneshot::Receiver<bool>>,
    ) {
        let ok = if let Some(rx) = web_done_rx {
            match tokio::time::timeout(Duration::from_secs(90), rx).await {
                Ok(Ok(done)) => done,
                _ => false,
            }
        } else {
            if start_conversation {
                self.station.set_wake_sound(false).await;
            }
            self.station
                .announce(url, text, start_conversation, Duration::from_secs(60))
                .await
        };
        if self.inner.lock().await.turn_seq != epoch {
            return;
        }
        if ok {
            self.handle_announcement_finished(start_conversation, Some(epoch))
                .await;
        } else {
            self.return_to_idle().await;
            self.after_return_to_idle_realtime().await;
        }
    }

    pub async fn handle_announcement_finished(
        self: &Arc<Self>,
        announce_started_conversation: bool,
        expected_epoch: Option<u64>,
    ) {
        let decision = {
            let mut g = self.inner.lock().await;
            if g.state != FsmState::Speaking {
                return;
            }
            if let Some(ep) = expected_epoch {
                if g.turn_seq != ep {
                    return;
                }
            }
            let rt_ctx = g.completed_realtime_turn.take().filter(|ctx| {
                expected_epoch.is_none_or(|ep| ctx.turn_epoch == ep)
            });
            let (assistant_text, llm_directive) = if let Some(ctx) = rt_ctx {
                if !ctx.user_transcript.trim().is_empty() && g.session_state.last_user_act.is_none()
                {
                    let cls = g.policy.classify_user_utterance(
                        &ctx.user_transcript,
                        g.session_state.last_assistant_act,
                        false,
                        g.session_state.turn_count,
                    );
                    g.current_user_act = cls.act;
                    g.session_state.last_user_act = Some(cls.act);
                }
                (ctx.assistant_transcript, None)
            } else {
                (g.assistant_full_text.clone(), g.current_llm_directive)
            };
            let was_filler = std::mem::take(&mut g.realtime_filler_turn);
            let delegation_in_flight = g.realtime_delegation_in_flight;
            let post_delegation_fu = std::mem::take(&mut g.post_delegation_followup);
            let assistant_act = g.policy.classify_assistant_utterance(&assistant_text);
            let mut dec = g.policy.decide_post_turn(
                g.current_user_act,
                assistant_act,
                llm_directive,
                &g.session_state,
                g.current_is_local_command,
            );
            if delegation_in_flight
                || was_filler
                || g.turn_audio_target != ResponseAudioTarget::Station
            {
                dec.should_continue = false;
            } else if post_delegation_fu
                && g.policy.mode != DialogueMode::Off
                && !self.state_store.is_station_media_audible()
            {
                dec.should_continue = true;
                dec.follow_up_window_sec = POST_DELEGATION_FOLLOWUP_SEC;
                dec.close_reason = None;
            }
            g.session_state.last_assistant_act = Some(assistant_act);
            g.session_state.last_score = dec.score;
            g.session_state.last_window_sec = dec.follow_up_window_sec;
            g.session_state.last_close_reason = dec.close_reason;
            self.sync_dialogue_metrics_locked(&g);
            dec
        };

        if self.is_web_live_active().await {
            // Transition Speaking -> Idle before resuming Listening so handle_wake_or_start(false)
            // enters Listening cleanly without triggering a false mid-speech barge-in abort.
            {
                let mut g = self.inner.lock().await;
                if g.state == FsmState::Speaking && expected_epoch.is_none_or(|ep| g.turn_seq == ep)
                {
                    self.transition_locked(&mut g, FsmState::Idle, None);
                }
            }
            tokio::spawn(Arc::clone(self).resume_web_live_listening());
            return;
        }

        if decision.should_continue {
            let recycle_stale = {
                let mut g = self.inner.lock().await;
                if g.state == FsmState::Speaking
                    && expected_epoch.is_none_or(|ep| g.turn_seq == ep)
                    && g.realtime_local_fallback_active
                    && g.realtime_stale_response_in_flight
                    && Self::has_active_realtime_locked(&g)
                {
                    g.realtime_stale_response_in_flight = false;
                    true
                } else {
                    false
                }
            };
            if recycle_stale {
                warn!(
                    "Recycling Realtime WS session before FollowUp after stale response overlapped local fallback"
                );
                self.shutdown_realtime_inner(None, true, true, false).await;
                self.inner.lock().await.realtime_reconnect_pending = true;
            }

            if !announce_started_conversation {
                self.reopen_followup_mic_silent_wav().await;
            }

            let new_session_id = Uuid::new_v4();
            let window_sec = decision.follow_up_window_sec.max(0.1);
            let voice_cfg = self.voice_config.lock().await.clone();
            let (entered_followup, skip_vad_reset, should_schedule_reconnect, vad_opts) = {
                let mut g = self.inner.lock().await;
                if g.state != FsmState::Speaking
                    || expected_epoch.is_some_and(|ep| g.turn_seq != ep)
                {
                    (false, false, false, VadResetOptions::default())
                } else {
                    g.ducked = true;
                    g.audio_buffer.clear();
                    g.session_id = new_session_id;
                    g.session_state.session_id = new_session_id.to_string();
                    g.utterance_finalized = false;
                    let was_local_fallback = g.realtime_local_fallback_active;
                    let has_alive_rt = Self::has_active_realtime_locked(&g);
                    let sched_reconnect = !has_alive_rt && g.realtime_reconnect_pending;
                    if sched_reconnect {
                        g.realtime_reconnect_pending = false;
                    }
                    g.realtime_local_fallback_active = false;
                    if was_local_fallback {
                        Self::refresh_post_fallback_suppression_locked(&mut g, Instant::now());
                    }
                    Self::clear_realtime_pending_audio_locked(&g);
                    g.realtime_turn_active = has_alive_rt;
                    g.realtime_response_started = false;
                    g.realtime_speech_detected = false;
                    g.realtime_last_speech_at = None;
                    g.realtime_transcript_activity_at = None;
                    g.realtime_user_transcript_done = false;
                    g.realtime_speech_gate.reset();
                    Self::cancel_realtime_watchdog_locked(&mut g);
                    g.realtime_user_transcript.clear();
                    g.realtime_user_recorded = false;
                    g.realtime_turn_delegated = false;
                    g.realtime_delegation_completed_at = None;
                    g.current_turn_delegation_ms = None;
                    g.assistant_full_text.clear();
                    g.first_audio_seen = false;
                    g.utterance_started_at = Some(Instant::now());
                    g.response_started_at = None;
                    g.followup_started_at = Some(Instant::now());
                    g.followup_window_sec = window_sec;
                    self.transition_locked(&mut g, FsmState::FollowUp, None);
                    self.sync_dialogue_metrics_locked(&g);
                    self.spawn_followup_timeout_locked(
                        &mut g,
                        window_sec,
                        "Follow-up window timed out",
                    );
                    let opts = Self::follow_up_vad_options(&g.policy, &voice_cfg, window_sec);
                    (true, has_alive_rt, sched_reconnect, opts)
                }
            };
            if !entered_followup {
                return;
            }

            self.state_store.update_media(|m| m.ducking_active = true);
            self.state_store
                .update_station(|s| s.led_state = "listening".to_string());
            if !skip_vad_reset {
                let _ = self
                    .ml
                    .vad_reset_with_options(&new_session_id.to_string(), vad_opts)
                    .await;
            }
            if should_schedule_reconnect {
                self.maybe_schedule_realtime_reconnect().await;
            }
        } else {
            self.return_to_idle_with_reason(decision.close_reason).await;
            self.after_return_to_idle_realtime().await;
        }
    }

    async fn abort_active_response(&self, interrupt_opencode: bool, abort_audio_task: bool) {
        let (
            clip_id,
            tts_task,
            vf_task,
            ann_task,
            guard_task,
            audio_task,
            thread_id,
            turn_id,
            was_opencode_turn,
            send_pending_stt_end,
        ) = {
            let mut g = self.inner.lock().await;
            Self::cancel_thinking_stt_grace_locked(&mut g);
            let send_pending_stt_end = g.station_stt_deferred_pending
                && !g.station_stt_end_sent
                && g.web_live_tx.is_none();
            g.station_stt_deferred_pending = false;
            if send_pending_stt_end {
                g.station_stt_end_sent = true;
            }
            self.bump_turn_seq_locked(&mut g);
            let clip_id = g.active_clip_id.take();
            let tts_task = g.tts_worker_task.take();
            let vf_task = g.voice_front_task.take();
            let ann_task = g.announce_task.take();
            let guard_task = g.turn_guard_task.take();
            let audio_task = if abort_audio_task {
                g.process_audio_task.take()
            } else {
                None
            };
            let thread_id = g.voice_thread_id.clone();
            let turn_id = g.active_turn_id.take();
            let was_opencode_turn = g.active_opencode_turn_epoch.take().is_some();
            if was_opencode_turn {
                g.retire_aborted_opencode_turn_ids(turn_id.as_deref());
            } else {
                g.active_opencode_seen_ids.clear();
            }
            // Abort all task handles synchronously before closing phrase_tx or awaiting
            // so run_tts_pipeline cannot wake and issue a duplicate publish_stream_abort.
            for handle in [&guard_task, &vf_task, &audio_task, &tts_task, &ann_task]
                .into_iter()
                .flatten()
            {
                if !is_current_task(handle) {
                    handle.abort();
                }
            }
            if let Some(tx) = g.phrase_tx.take() {
                let _ = tx.send(None);
            }
            if let Some(waiter) = g.web_reply_waiter.take() {
                let _ = waiter.send(Err("interrupted".to_string()));
            }
            if let Some(done_tx) = g.web_playback_done_tx.take() {
                let _ = done_tx.send(false);
            }
            (
                clip_id,
                tts_task,
                vf_task,
                ann_task,
                guard_task,
                audio_task,
                thread_id,
                turn_id,
                was_opencode_turn,
                send_pending_stt_end,
            )
        };

        if send_pending_stt_end {
            self.station.send_stt_end("").await;
        }
        if let Some(cid) = clip_id {
            self.publish_stream_abort(&cid).await;
        }
        self.state_store.clear_active_turn();
        abort_and_await_if_not_current(guard_task).await;
        abort_and_await_if_not_current(vf_task).await;
        abort_and_await_if_not_current(audio_task).await;
        abort_and_await_if_not_current(tts_task).await;
        abort_and_await_if_not_current(ann_task).await;
        if interrupt_opencode && was_opencode_turn && self.opencode.is_connected() {
            if let (Some(tid), Some(_turn_id)) = (thread_id, turn_id) {
                if let Err(err) = self.opencode.interrupt_session(&tid).await {
                    warn!("Failed to interrupt OpenCode session during barge-in: {err}");
                }
            }
        }
    }

    async fn spawn_interactive_turn_guard(self: &Arc<Self>, epoch: u64) {
        let prev = {
            let mut g = self.inner.lock().await;
            if g.turn_seq != epoch {
                return;
            }
            let this = Arc::clone(self);
            let handle = tokio::spawn(async move {
                this.run_interactive_turn_guard(
                    epoch,
                    THINKING_HOLD_FEEDBACK_DELAY,
                    INTERACTIVE_TURN_TIMEOUT,
                )
                .await;
            });
            g.turn_guard_task.replace(handle)
        };
        abort_join_handle_if_not_current(prev);
    }

    async fn wait_for_hold_cue_clear(&self, epoch: u64) {
        while self.hold_cue_active.load(Ordering::SeqCst) {
            if self.turn_seq_mirror.load(Ordering::SeqCst) != epoch {
                break;
            }
            let notified = self.hold_cue_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.hold_cue_active.load(Ordering::SeqCst)
                || self.turn_seq_mirror.load(Ordering::SeqCst) != epoch
            {
                break;
            }
            notified.await;
        }
    }

    /// Guard a single interactive `engram_voice` turn:
    /// 1) After `hold_delay` still in `THINKING` before any token/audio starts (and not waiting on
    ///    approval/user input), play a short spoken Russian hold cue without disturbing the LLM turn.
    /// 2) After `turn_timeout` still stalled in `THINKING` before streaming starts (exempting
    ///    pending approvals / user-input forms and resetting the deadline when they finish),
    ///    abort only `voice_main`, speak a brief apology, and return cleanly to `IDLE`.
    async fn run_interactive_turn_guard(
        self: Arc<Self>,
        epoch: u64,
        hold_delay: Duration,
        turn_timeout: Duration,
    ) {
        enum GuardOutcome {
            Done,
            WaitForInput,
            TimedOut(
                bool,
                ResponseAudioTarget,
                Option<tokio::sync::oneshot::Sender<Result<String, String>>>,
            ),
        }

        let started = tokio::time::Instant::now();
        let mut deadline = started + turn_timeout;

        if hold_delay < turn_timeout {
            tokio::time::sleep_until(started + hold_delay).await;
            let (early_exit, hold_target) = {
                let g = self.inner.lock().await;
                if g.turn_seq != epoch
                    || g.turn_completed
                    || g.first_audio_seen
                    || g.first_token_seen
                {
                    (true, None)
                } else if g.state == FsmState::Thinking
                    && g.current_turn_speak
                    && g.turn_audio_target != ResponseAudioTarget::None
                    && !self.state_store.has_pending_approval_or_user_input()
                {
                    (false, Some(g.turn_audio_target))
                } else {
                    (false, None)
                }
            };
            if early_exit {
                return;
            }
            if let Some(target) = hold_target {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if !remaining.is_zero() {
                    self.play_thinking_hold_cue(epoch, target, remaining).await;
                }
            }
        }

        loop {
            let now = tokio::time::Instant::now();
            if now < deadline {
                let notified = self.turn_guard_notify.notified();
                tokio::select! {
                    _ = tokio::time::sleep_until(deadline) => {}
                    _ = notified => {
                        let still_waiting_first_token = {
                            let g = self.inner.lock().await;
                            g.turn_seq == epoch
                                && !g.turn_completed
                                && !g.first_token_seen
                                && !g.first_audio_seen
                        };
                        if !still_waiting_first_token {
                            return;
                        }
                        deadline = tokio::time::Instant::now() + turn_timeout;
                        continue;
                    }
                }
            }

            let outcome = {
                let mut g = self.inner.lock().await;
                if g.turn_seq != epoch
                    || g.turn_completed
                    || g.first_token_seen
                    || g.first_audio_seen
                {
                    GuardOutcome::Done
                } else if g.state == FsmState::AwaitingApproval
                    || self.state_store.has_pending_approval_or_user_input()
                {
                    GuardOutcome::WaitForInput
                } else if g.state == FsmState::Thinking {
                    let silent = !g.current_turn_speak;
                    let target = g.turn_audio_target;
                    let waiter = g.web_reply_waiter.take();
                    GuardOutcome::TimedOut(silent, target, waiter)
                } else {
                    GuardOutcome::Done
                }
            };

            match outcome {
                GuardOutcome::Done => return,
                GuardOutcome::WaitForInput => {
                    let notified = self.turn_guard_notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    let still_waiting = self.state_store.has_pending_approval_or_user_input()
                        || self.inner.lock().await.state == FsmState::AwaitingApproval;
                    if !still_waiting {
                        deadline = tokio::time::Instant::now() + turn_timeout;
                        continue;
                    }
                    notified.await;
                    deadline = tokio::time::Instant::now() + turn_timeout;
                }
                GuardOutcome::TimedOut(was_silent_turn, turn_target, web_waiter) => {
                    warn!(
                        epoch,
                        timeout_sec = turn_timeout.as_secs(),
                        "Interactive engram_voice turn timed out; aborting voice_main and returning to IDLE"
                    );
                    if let Some(tx) = web_waiter {
                        let _ = tx.send(Err("timeout".to_string()));
                    }
                    self.abort_active_response(true, true).await;
                    if !was_silent_turn && turn_target != ResponseAudioTarget::None {
                        let _ = self
                            .speak_one_shot_for_target(
                                INTERACTIVE_TURN_TIMEOUT_PHRASE_RU,
                                false,
                                turn_target,
                            )
                            .await;
                    }
                    self.return_to_idle().await;
                    self.after_return_to_idle_realtime().await;
                    return;
                }
            }
        }
    }

    /// Best-effort startup/warmup pre-synthesis of the `"Секунду…"` thinking hold cue so
    /// network stalls >3.5 s never pay TTS synthesis latency before speaking the cue.
    pub async fn prewarm_hold_cue(&self) -> bool {
        let sig = {
            let vc = self.voice_config.lock().await;
            hold_cue_voice_signature(&vc, self.ml.tts_sample_rate())
        };
        if let Some(cached) = self.hold_cue_cache.lock().await.as_ref() {
            if cached.voice_signature == sig {
                return true;
            }
        }
        match self.ml.tts_synthesize(THINKING_HOLD_PHRASE_RU).await {
            Ok(audio) => {
                debug!(
                    bytes = audio.pcm16.len(),
                    sample_rate = audio.sample_rate,
                    engine = %audio.engine,
                    "Pre-cached thinking hold cue PCM"
                );
                *self.hold_cue_cache.lock().await = Some(CachedHoldCue {
                    voice_signature: sig,
                    audio,
                });
                true
            }
            Err(err) => {
                debug!("Thinking hold cue pre-cache skipped: {err}");
                false
            }
        }
    }

    async fn load_or_synthesize_hold_cue(&self) -> Option<crate::ml_client::TtsAudio> {
        let sig = {
            let vc = self.voice_config.lock().await;
            hold_cue_voice_signature(&vc, self.ml.tts_sample_rate())
        };
        if let Some(cached) = self.hold_cue_cache.lock().await.as_ref() {
            if cached.voice_signature == sig {
                return Some(cached.audio.clone());
            }
        }
        match self.ml.tts_synthesize(THINKING_HOLD_PHRASE_RU).await {
            Ok(audio) => {
                *self.hold_cue_cache.lock().await = Some(CachedHoldCue {
                    voice_signature: sig,
                    audio: audio.clone(),
                });
                Some(audio)
            }
            Err(err) => {
                debug!("Thinking hold cue TTS skipped: {err}");
                None
            }
        }
    }

    async fn play_thinking_hold_cue(
        &self,
        epoch: u64,
        target: ResponseAudioTarget,
        max_wait: Duration,
    ) {
        struct HoldCueGuard {
            active: Arc<AtomicBool>,
            notify: Arc<tokio::sync::Notify>,
        }
        impl Drop for HoldCueGuard {
            fn drop(&mut self) {
                self.active.store(false, Ordering::SeqCst);
                self.notify.notify_waiters();
            }
        }

        let Some(mut tts_audio) = self.load_or_synthesize_hold_cue().await else {
            return;
        };
        self.apply_local_tts_output_gain(&mut tts_audio).await;

        let play_timeout = max_wait.min(Duration::from_secs(6));
        if play_timeout.is_zero() {
            return;
        }

        enum PreparedHoldCue {
            Station {
                clip_id: String,
                url: String,
            },
            WebLive {
                clip_id: String,
                done_rx: tokio::sync::oneshot::Receiver<bool>,
            },
        }

        // Atomically verify no real tokens/audio/clips started and arm the hold-cue gate under
        // self.inner so real TTS cannot overlap Station 2 announce_waiter or WebLive playback_done.
        let (prepared, _hold_guard) = {
            let mut g = self.inner.lock().await;
            if g.turn_seq != epoch
                || g.state != FsmState::Thinking
                || g.turn_completed
                || g.first_audio_seen
                || g.first_token_seen
                || g.active_clip_id.is_some()
                || self.state_store.has_pending_approval_or_user_input()
            {
                return;
            }
            let prep = match target {
                ResponseAudioTarget::Station => {
                    if Self::current_web_live_target_locked(&g).is_some() {
                        return;
                    }
                    let (clip_id, url) = self
                        .audio_publisher
                        .create_static_wav_clip(&tts_audio.pcm16, tts_audio.sample_rate);
                    g.active_clip_id = Some(clip_id.clone());
                    PreparedHoldCue::Station { clip_id, url }
                }
                ResponseAudioTarget::WebLive(sid) if g.web_live_session_id == Some(sid) => {
                    let Some(tx) = g.web_live_tx.clone() else {
                        return;
                    };
                    let clip_id = format!("web:{}", Uuid::new_v4().simple());
                    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
                    if let Some(prev) = g.web_playback_done_tx.take() {
                        let _ = prev.send(false);
                    }
                    g.web_playback_done_tx = Some(done_tx);
                    g.active_clip_id = Some(clip_id.clone());
                    let _ = tx.send(WebVoiceOutEvent::AudioStart {
                        sample_rate: tts_audio.sample_rate,
                    });
                    let _ = tx.send(WebVoiceOutEvent::AudioChunk(tts_audio.pcm16));
                    let _ = tx.send(WebVoiceOutEvent::AudioEnd);
                    PreparedHoldCue::WebLive { clip_id, done_rx }
                }
                _ => return,
            };
            self.hold_cue_active.store(true, Ordering::SeqCst);
            let guard = HoldCueGuard {
                active: Arc::clone(&self.hold_cue_active),
                notify: Arc::clone(&self.hold_cue_notify),
            };
            (prep, guard)
        };

        match prepared {
            PreparedHoldCue::Station { clip_id, url } => {
                self.flush_deferred_station_stt_end().await;
                let completed = self
                    .station
                    .announce(&url, THINKING_HOLD_PHRASE_RU, false, play_timeout)
                    .await;
                let (still_thinking, should_abort_clip) = {
                    let mut g = self.inner.lock().await;
                    let owns_clip = g.active_clip_id.as_deref() == Some(clip_id.as_str());
                    if owns_clip {
                        g.active_clip_id = None;
                    }
                    (
                        g.turn_seq == epoch && g.state == FsmState::Thinking,
                        !completed && owns_clip && g.turn_seq == epoch,
                    )
                };
                if should_abort_clip {
                    self.audio_publisher.abort_clip(&clip_id).await;
                }
                if still_thinking {
                    self.state_store.update_station(|st| {
                        st.led_state = "thinking".to_string();
                    });
                }
            }
            PreparedHoldCue::WebLive { clip_id, done_rx } => {
                let res = tokio::time::timeout(play_timeout, done_rx).await;
                let should_abort = {
                    let mut g = self.inner.lock().await;
                    let owns_clip = g.active_clip_id.as_deref() == Some(clip_id.as_str());
                    if owns_clip {
                        g.active_clip_id = None;
                    }
                    matches!(res, Err(_)) && owns_clip && g.turn_seq == epoch
                };
                if should_abort {
                    self.publish_stream_abort(&clip_id).await;
                }
            }
        }
    }

    pub async fn speak_one_shot(&self, text: &str, start_conversation: bool) -> bool {
        let target = {
            let g = self.inner.lock().await;
            Self::current_web_live_target_locked(&g).unwrap_or(ResponseAudioTarget::Station)
        };
        self.speak_one_shot_for_target(text, start_conversation, target)
            .await
    }

    pub async fn speak_one_shot_for_target(
        &self,
        text: &str,
        start_conversation: bool,
        target: ResponseAudioTarget,
    ) -> bool {
        let mode = self.tts_normalization_mode().await;
        let tts_text = if mode.normalizes_tts() {
            crate::dialogue::tts_normalizer::normalize_for_tts(text)
        } else {
            text.trim().to_string()
        };
        if tts_text.is_empty() {
            return false;
        }
        let (resolved_target, entered_speaking, epoch) = {
            let mut g = self.inner.lock().await;
            let eff = Self::resolve_deferred_audio_target_locked(&g, target);
            if !Self::can_deliver_audio_locked(&g, eff) {
                (ResponseAudioTarget::None, false, g.turn_seq)
            } else {
                let entered = Self::can_deliver_background_notification_locked(&g);
                let ep = if entered {
                    if g.state == FsmState::Listening {
                        Self::cancel_realtime_watchdog_locked(&mut g);
                        g.realtime_turn_active = false;
                        g.audio_buffer.clear();
                        g.utterance_finalized = true;
                    }
                    let ep = self.bump_turn_seq_locked(&mut g);
                    self.transition_locked(&mut g, FsmState::Speaking, None);
                    ep
                } else {
                    g.turn_seq
                };
                (eff, entered, ep)
            }
        };
        if resolved_target == ResponseAudioTarget::None {
            if let ResponseAudioTarget::WebLive(sid) = target {
                info!(
                    session_id = sid,
                    "Suppressing one-shot voice playback: no active web live session"
                );
            }
            return false;
        }
        let target = resolved_target;
        let is_station = target == ResponseAudioTarget::Station;
        if is_station {
            self.flush_deferred_station_stt_end().await;
        }
        if entered_speaking && is_station {
            self.sync_background_work_led().await;
            self.set_ducking(true).await;
        }

        let tts_audio = match self.ml.tts_synthesize(&tts_text).await {
            Ok(mut a) => {
                self.apply_local_tts_output_gain(&mut a).await;
                self.state_store.record_tts_chunk_latency(a.latency_ms);
                info!(
                    chunk_ms = format_args!("{:.1}", a.latency_ms),
                    bytes = a.pcm16.len(),
                    chars = tts_text.chars().count(),
                    engine = %a.engine,
                    "One-shot TTS synthesized"
                );
                a
            }
            Err(err) => {
                warn!("speak_one_shot TTS failed: {err}");
                let should_idle = {
                    let g = self.inner.lock().await;
                    entered_speaking && g.state == FsmState::Speaking && g.turn_seq == epoch
                };
                if should_idle {
                    self.return_to_idle().await;
                    if self.state() == FsmState::Idle && self.is_web_live_active().await {
                        if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade) {
                            tokio::spawn(this.resume_web_live_listening());
                        }
                    }
                }
                return false;
            }
        };

        if !entered_speaking {
            self.wait_for_hold_cue_clear(epoch).await;
        }

        let result = if !is_station {
            let Some((clip_id, _, web_rx_opt)) = self
                .publish_stream_start_for_target(tts_audio.sample_rate, target)
                .await
            else {
                let should_idle = {
                    let g = self.inner.lock().await;
                    entered_speaking && g.state == FsmState::Speaking && g.turn_seq == epoch
                };
                if should_idle {
                    self.return_to_idle().await;
                    if self.state() == FsmState::Idle && self.is_web_live_active().await {
                        if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade) {
                            tokio::spawn(this.resume_web_live_listening());
                        }
                    }
                }
                return false;
            };
            {
                let mut g = self.inner.lock().await;
                if g.turn_seq != epoch || (entered_speaking && g.state != FsmState::Speaking) {
                    drop(g);
                    self.publish_stream_abort(&clip_id).await;
                    return false;
                }
                g.active_clip_id = Some(clip_id.clone());
            }
            self.publish_stream_chunk(&clip_id, tts_audio.pcm16).await;
            self.publish_stream_finish(&clip_id).await;
            let ok = if let Some(web_rx) = web_rx_opt {
                match tokio::time::timeout(Duration::from_secs(60), web_rx).await {
                    Ok(Ok(done)) => done,
                    _ => false,
                }
            } else {
                false
            };
            let should_idle = {
                let mut g = self.inner.lock().await;
                if g.active_clip_id.as_deref() == Some(clip_id.as_str()) {
                    g.active_clip_id = None;
                }
                entered_speaking && g.state == FsmState::Speaking && g.turn_seq == epoch
            };
            if should_idle {
                self.return_to_idle().await;
                if self.state() == FsmState::Idle && self.is_web_live_active().await {
                    if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade) {
                        tokio::spawn(this.resume_web_live_listening());
                    }
                }
            }
            return ok;
        } else {
            let (clip_id, url) = self
                .audio_publisher
                .create_static_wav_clip(&tts_audio.pcm16, tts_audio.sample_rate);
            {
                let mut g = self.inner.lock().await;
                if g.turn_seq != epoch || (entered_speaking && g.state != FsmState::Speaking) {
                    drop(g);
                    self.audio_publisher.abort_clip(&clip_id).await;
                    return false;
                }
                g.active_clip_id = Some(clip_id.clone());
            }

            if start_conversation {
                self.station.set_wake_sound(false).await;
            }
            let res = self
                .station
                .announce(&url, text, start_conversation, Duration::from_secs(60))
                .await;

            let should_idle = {
                let mut g = self.inner.lock().await;
                if g.active_clip_id.as_deref() == Some(clip_id.as_str()) {
                    g.active_clip_id = None;
                }
                entered_speaking && g.state == FsmState::Speaking && g.turn_seq == epoch
            };
            if should_idle {
                self.return_to_idle().await;
            }
            res
        };
        result
    }

    // --- Voice + Dashboard Approval UX ---

    pub async fn handle_user_input_request(
        &self,
        req: OpenCodeUserInputRequest,
    ) -> HashMap<String, Vec<String>> {
        let timeout_sec = self.config.approval_timeout_sec.max(180.0);
        let timeout_dur = Duration::from_secs_f64(timeout_sec);

        let (record, rx) = self.state_store.create_user_input_request(
            &req.session_id,
            req.turn_id.clone(),
            req.questions,
            timeout_sec,
        );

        if let Some(first_q) = record.questions.first() {
            let opt_labels: Vec<String> =
                first_q.options.iter().map(|o| o.label.clone()).collect();
            self.notify_choice_to_phone(Some(&first_q.question), opt_labels);
        }

        let is_voice_main = {
            let g = self.inner.lock().await;
            g.voice_thread_id
                .as_deref()
                .is_some_and(|id| id == req.session_id)
        };

        let step_id = format!("uinp-{}", record.request_id);
        if is_voice_main {
            self.state_store.update_active_turn(|t| {
                t.phase = "waiting_input".to_string();
                t.steps.push(ThinkingStep {
                    id: step_id.clone(),
                    kind: ThinkingStepKind::Approval,
                    label: "Ожидание выбора пользователя".to_string(),
                    detail: record.questions.first().map(|q| q.question.clone()),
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
            });
        }

        let answers = match tokio::time::timeout(timeout_dur, rx).await {
            Ok(Ok(ans)) => ans,
            Ok(Err(_)) | Err(_) => {
                self.state_store
                    .resolve_user_input_request(&record.request_id, HashMap::new(), true);
                HashMap::new()
            }
        };

        if is_voice_main {
            self.state_store.update_active_turn(|t| {
                let now = unix_ms_now();
                if let Some(step) = t.steps.iter_mut().find(|s| s.id == step_id) {
                    step.status = if answers.is_empty() {
                        ThinkingStepStatus::Failed
                    } else {
                        ThinkingStepStatus::Completed
                    };
                    step.finished_at = Some(now);
                    step.duration_ms = Some(now.saturating_sub(step.started_at));
                }
                if t.phase == "waiting_input" {
                    t.phase = "thinking".to_string();
                }
            });
        }

        self.turn_guard_notify.notify_waiters();
        answers
    }

    pub async fn handle_approval_request(&self, req: OpenCodeApprovalRequest) -> ApprovalDecision {
        let timeout_sec = self.dialogue_settings.read().unwrap().approval_timeout_sec;
        let timeout_dur = Duration::from_secs_f64(timeout_sec.max(0.05));

        let (is_voice_main, bg_req_cb, bg_res_cb) = {
            let g = self.inner.lock().await;
            let is_vm = g
                .voice_thread_id
                .as_deref()
                .is_some_and(|id| id == req.session_id);
            (
                is_vm,
                g.bg_approval_request.clone(),
                g.bg_approval_resolved.clone(),
            )
        };

        // Background worker approval path (does not hijack voice_main FSM)
        if !is_voice_main && !req.session_id.is_empty() {
            if let Some(cb) = bg_req_cb {
                let pre_aid = format!("appr-{}", &Uuid::new_v4().simple().to_string()[..8]);
                if cb(req.session_id.clone(), req.command.clone(), pre_aid.clone()).await {
                    let (record, rx) = self.state_store.create_approval(
                        &req.command,
                        format!("background ({})", req.session_id),
                        timeout_sec,
                        Some(pre_aid),
                    );
                    let (approved, reason) = match tokio::time::timeout(timeout_dur, rx).await {
                        Ok(Ok(true)) => (true, "approved".to_string()),
                        Ok(Ok(false)) => (false, "denied".to_string()),
                        Ok(Err(_)) => {
                            self.state_store.resolve_approval(
                                &record.approval_id,
                                false,
                                "timeout",
                                true,
                            );
                            (false, "denied".to_string())
                        }
                        Err(_) => {
                            self.state_store.resolve_approval(
                                &record.approval_id,
                                false,
                                "timeout",
                                true,
                            );
                            (false, "timeout".to_string())
                        }
                    };
                    if let Some(res_cb) = bg_res_cb {
                        res_cb(req.session_id.clone(), approved).await;
                    }
                    let voice_cleanup = {
                        let mut g = self.inner.lock().await;
                        if g.active_approval_id.as_deref() == Some(record.approval_id.as_str()) {
                            g.active_approval_id = None;
                            let target = g
                                .bg_approval_target
                                .take()
                                .unwrap_or(ResponseAudioTarget::Station);
                            let was_awaiting = g.state == FsmState::AwaitingApproval;
                            let clip_to_abort = if was_awaiting {
                                g.active_clip_id.take()
                            } else {
                                None
                            };
                            Some((was_awaiting, target, clip_to_abort))
                        } else {
                            None
                        }
                    };
                    if let Some((was_awaiting, approval_target, clip_to_abort)) = voice_cleanup {
                        if let Some(cid) = clip_to_abort {
                            self.publish_stream_abort(&cid).await;
                        }
                        if was_awaiting {
                            if !approved {
                                let cancel_msg = "Не подтверждено, действие отменено.";
                                self.state_store
                                    .add_transcript("assistant", cancel_msg, None);
                                let _ = self
                                    .speak_one_shot_for_target(cancel_msg, false, approval_target)
                                    .await;
                            }
                            self.return_to_idle().await;
                            if let Some(this) =
                                self.self_ref.get().and_then(std::sync::Weak::upgrade)
                            {
                                this.after_return_to_idle_realtime().await;
                            }
                        }
                    }
                    self.turn_guard_notify.notify_waiters();
                    return ApprovalDecision { approved, reason };
                }
            }
        }

        // Interactive voice_main approval path
        let initiator = if is_voice_main {
            "voice_main (OpenCode)".to_string()
        } else {
            let tid = if req.session_id.is_empty() {
                "opencode"
            } else {
                &req.session_id
            };
            format!("background ({tid})")
        };
        let (record, rx) =
            self.state_store
                .create_approval(&req.command, initiator, timeout_sec, None);

        let (prev_state, new_session_id, approval_target) = {
            let mut g = self.inner.lock().await;
            let prev = g.state;
            let target = g.last_user_audio_target;
            let sid = Uuid::new_v4();
            g.active_approval_id = Some(record.approval_id.clone());
            g.audio_buffer.clear();
            g.session_id = sid;
            g.utterance_finalized = false;
            self.transition_locked(&mut g, FsmState::AwaitingApproval, None);
            (prev, sid, target)
        };
        let _ = self.ml.vad_reset(&new_session_id.to_string()).await;
        if approval_target == ResponseAudioTarget::Station {
            self.set_ducking(true).await;
        }

        let appr_step_id = format!("appr-{}", record.approval_id);
        if is_voice_main {
            self.state_store.update_active_turn(|t| {
                t.phase = "waiting_approval".to_string();
                t.steps.push(ThinkingStep {
                    id: appr_step_id.clone(),
                    kind: ThinkingStepKind::Approval,
                    label: "Ожидает подтверждения".to_string(),
                    detail: Some(req.command.clone()),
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
            });
        }

        let prompt = format!(
            "Чтобы {}, нужно подтверждение. Сказать \"подтверждаю\" или \"отмена\"?",
            req.command
        );
        self.state_store.add_transcript("assistant", &prompt, None);

        let _ = self
            .speak_one_shot_for_target(
                &prompt,
                approval_target == ResponseAudioTarget::Station,
                approval_target,
            )
            .await;

        let (approved, reason) = match tokio::time::timeout(timeout_dur, rx).await {
            Ok(Ok(true)) => (true, "approved".to_string()),
            Ok(Ok(false)) => (false, "denied".to_string()),
            Ok(Err(_)) => {
                self.state_store
                    .resolve_approval(&record.approval_id, false, "timeout", true);
                (false, "denied".to_string())
            }
            Err(_) => {
                self.state_store
                    .resolve_approval(&record.approval_id, false, "timeout", true);
                (false, "timeout".to_string())
            }
        };

        self.inner.lock().await.active_approval_id = None;

        if is_voice_main {
            self.state_store.update_active_turn(|t| {
                let now = unix_ms_now();
                if let Some(step) = t.steps.iter_mut().find(|s| s.id == appr_step_id) {
                    step.status = if approved {
                        ThinkingStepStatus::Completed
                    } else {
                        ThinkingStepStatus::Failed
                    };
                    step.finished_at = Some(now);
                    step.duration_ms = Some(now.saturating_sub(step.started_at));
                }
                if t.phase == "waiting_approval" {
                    t.phase = "thinking".to_string();
                }
            });
        }

        if !approved {
            let cancel_msg = "Не подтверждено, действие отменено.";
            self.state_store
                .add_transcript("assistant", cancel_msg, None);
            let _ = self
                .speak_one_shot_for_target(cancel_msg, false, approval_target)
                .await;
        }

        let keep_thinking = {
            let mut g = self.inner.lock().await;
            let keep = matches!(prev_state, FsmState::Thinking | FsmState::Speaking)
                && g.active_turn_id.is_some()
                && (g.voice_thread_id.is_none()
                    || g.voice_thread_id.as_deref() == Some(req.session_id.as_str()));
            if keep {
                self.transition_locked(&mut g, FsmState::Thinking, None);
            }
            keep
        };
        if !keep_thinking {
            self.return_to_idle().await;
        }
        self.turn_guard_notify.notify_waiters();

        ApprovalDecision { approved, reason }
    }

    async fn prepare_realtime_session(self: &Arc<Self>, voice_cfg: &VoiceConfig) -> bool {
        let (existing_alive, existing_connected) = {
            let g = self.inner.lock().await;
            (
                g.realtime_session
                    .as_ref()
                    .is_some_and(|s| s.is_alive()),
                g.realtime_connected,
            )
        };
        if existing_alive {
            self.state_store.update_voice(|v| {
                v.realtime_status = if existing_connected {
                    "connected".to_string()
                } else {
                    "connecting".to_string()
                };
            });
            return true;
        }

        // Clean up any stale/dead session without disturbing an active turn or connect task.
        let (old_session, old_event_task) = {
            let mut g = self.inner.lock().await;
            g.realtime_session_gen = g.realtime_session_gen.wrapping_add(1);
            g.realtime_connected = false;
            (g.realtime_session.take(), g.realtime_event_task.take())
        };
        abort_join_handle_if_not_current(old_event_task);
        if let Some(s) = old_session {
            s.shutdown().await;
        }
        self.state_store
            .update_voice(|v| v.realtime_status = "connecting".to_string());

        let thread_id = match self.ensure_voice_thread().await {
            Ok(tid) => tid,
            Err(err) => {
                warn!("Failed to ensure OpenCode voice session for realtime: {err}");
                self.state_store.update_voice(|v| {
                    v.realtime_status = "fallback".to_string();
                    v.realtime_last_fallback_reason = Some(format!("create_session error: {err}"));
                });
                return false;
            }
        };

        if !voice_cfg.is_realtime_configured() {
            warn!("Realtime voice requested but voice.realtime.api_key is not configured");
            self.state_store.update_voice(|v| {
                v.realtime_configured = false;
                v.realtime_status = if voice_cfg.realtime_fallback_local {
                    "fallback".to_string()
                } else {
                    "error".to_string()
                };
                v.realtime_last_fallback_reason =
                    Some("Alibaba Cloud API key is not configured".to_string());
            });
            return false;
        }

        let settings = self.state_store.media_playback_settings();
        let mut prompt = build_realtime_voice_prompt(&voice_cfg.realtime_prompt, settings);
        let handoff_block = self
            .inner
            .lock()
            .await
            .active_thread
            .as_ref()
            .and_then(handoff_block_from_thread);
        if let Some(block) = handoff_block {
            prompt.push_str("\n\n");
            prompt.push_str(&block);
        }
        let oc_cfg = self.opencode.effective_config();
        let rt_cfg = RealtimeWsConfig {
            ws_url: oc_cfg.resolved_realtime_ws_url(voice_cfg),
            model: voice_cfg.realtime_model.clone(),
            api_key: voice_cfg.realtime_api_key.expose().trim().to_string(),
            workspace_id: oc_cfg.workspace_id.clone(),
            voice: voice_cfg.realtime_voice.clone(),
            turn_detection: voice_cfg.realtime_turn_detection.clone(),
            instructions: prompt,
            input_gain: voice_cfg.realtime_input_gain,
            agc_max_gain: voice_cfg.realtime_agc_max_gain,
            noise_gate_peak: voice_cfg.realtime_noise_gate_peak,
            output_gain: voice_cfg.realtime_output_gain,
            connect_timeout: DEFAULT_WS_CONNECT_TIMEOUT,
        };

        match RealtimeWsSession::start(Arc::clone(&self.opencode), thread_id, rt_cfg).await {
            Ok(session) => {
                let session = Arc::new(session);
                let Some(event_rx) = session.take_event_rx().await else {
                    session.shutdown().await;
                    return false;
                };
                let mut g = self.inner.lock().await;
                if g.web_live_tx.is_some() {
                    session.set_bypass_agc(true);
                }
                g.realtime_session_gen = g.realtime_session_gen.wrapping_add(1);
                g.realtime_idle_anchor = Instant::now();
                let session_gen = g.realtime_session_gen;
                let this = Arc::clone(self);
                let sess_for_task = Arc::clone(&session);
                let event_task = tokio::spawn(async move {
                    this.run_realtime_event_loop(Some(sess_for_task), event_rx, session_gen)
                        .await;
                });
                g.realtime_session = Some(session);
                g.realtime_event_task = Some(event_task);
                true
            }
            Err(err) => {
                warn!("Realtime WS startup failed: {err}");
                self.state_store.update_voice(|v| {
                    v.realtime_status = if voice_cfg.realtime_fallback_local {
                        "fallback".to_string()
                    } else {
                        "error".to_string()
                    };
                    v.realtime_last_fallback_reason =
                        Some(format!("Realtime WS start failed: {err}"));
                });
                false
            }
        }
    }

    async fn spawn_realtime_connect(self: &Arc<Self>, voice_cfg: VoiceConfig) {
        let this = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let ready = this.prepare_realtime_session(&voice_cfg).await;
            if ready {
                let (session_opt, pending, turn_active, should_schedule_idle) = {
                    let mut g = this.inner.lock().await;
                    g.realtime_connecting = false;
                    g.realtime_connect_task = None;
                    let active = g.realtime_turn_active
                        && !g.utterance_finalized
                        && matches!(g.state, FsmState::Listening | FsmState::FollowUp);
                    let pending = if active {
                        std::mem::take(&mut g.realtime_pending_audio)
                    } else {
                        g.realtime_pending_audio.clear();
                        VecDeque::new()
                    };
                    let sess = if active {
                        g.realtime_session.clone()
                    } else {
                        None
                    };
                    let sched_idle = !active && g.state == FsmState::Idle;
                    (sess, pending, active, sched_idle)
                };
                if let Some(session) = session_opt {
                    for frame in pending {
                        if let Err(err) = session.send_pcm16_16k(frame) {
                            warn!("Failed to flush buffered audio frame after async Realtime WS connect: {err}");
                            break;
                        }
                    }
                } else if !turn_active && should_schedule_idle {
                    this.schedule_realtime_idle_teardown().await;
                }
            } else {
                let (
                    fallback_seq,
                    session_id_for_vad,
                    has_enough_audio,
                    should_fallback,
                    should_idle,
                    should_schedule_idle_coord,
                ) = {
                    let mut g = this.inner.lock().await;
                    g.realtime_connecting = false;
                    g.realtime_connect_task = None;
                    g.realtime_pending_audio.clear();
                    let active = g.realtime_turn_active
                        && !g.realtime_response_started
                        && !g.utterance_finalized
                        && matches!(g.state, FsmState::Listening | FsmState::FollowUp);
                    if active && voice_cfg.realtime_fallback_local {
                        let enough = g.audio_buffer.len() >= 3200;
                        if !enough {
                            Self::cancel_realtime_watchdog_locked(&mut g);
                            g.realtime_turn_active = false;
                        }
                        (g.turn_seq, Some(g.session_id), enough, true, false, false)
                    } else if active {
                        g.realtime_turn_active = false;
                        g.utterance_finalized = true;
                        g.audio_buffer.clear();
                        (g.turn_seq, None, false, false, true, false)
                    } else {
                        (
                            g.turn_seq,
                            None,
                            false,
                            false,
                            false,
                            g.state == FsmState::Idle,
                        )
                    }
                };
                if should_fallback && has_enough_audio {
                    this.fallback_realtime_to_local(
                        "Async Realtime WS start failed",
                        fallback_seq,
                        false,
                        false,
                    )
                    .await;
                } else if should_fallback {
                    if let Some(sid) = session_id_for_vad {
                        let fresh_vc = this.voice_config.lock().await.clone();
                        if let Err(err) = this
                            .ml
                            .vad_reset_with_options(
                                &sid.to_string(),
                                Self::listening_vad_options(&fresh_vc),
                            )
                            .await
                        {
                            warn!("VAD reset failed on realtime fallback: {err}");
                        }
                        // Arm a bounded safety timeout so Listening cannot hang indefinitely
                        // if VoiceStop never arrives after async Realtime WS connect fails.
                        let timeout_sec = fresh_vc.vad_no_speech_timeout_sec.clamp(0.5, 60.0);
                        let fsm_ref = Arc::clone(&this);
                        let safety_handle = tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_secs_f64(timeout_sec)).await;
                            let should_idle = {
                                let g = fsm_ref.inner.lock().await;
                                g.turn_seq == fallback_seq
                                    && g.state == FsmState::Listening
                                    && !g.utterance_finalized
                                    && g.audio_buffer.len() < 3200
                            };
                            if should_idle {
                                warn!("Local fallback listening safety timeout ({timeout_sec}s) with <3200B audio; returning to Idle");
                                fsm_ref.station.send_stt_end("").await;
                                fsm_ref.return_to_idle().await;
                                fsm_ref.after_return_to_idle_realtime().await;
                            }
                        });
                        let prev_wd = this
                            .inner
                            .lock()
                            .await
                            .realtime_watchdog_task
                            .replace(safety_handle);
                        abort_join_handle_if_not_current(prev_wd);
                    }
                    this.maybe_schedule_realtime_reconnect().await;
                } else if should_idle {
                    this.return_to_idle().await;
                    this.maybe_schedule_realtime_reconnect().await;
                } else {
                    if should_schedule_idle_coord {
                        this.schedule_idle_coordinator().await;
                    }
                    this.maybe_schedule_realtime_reconnect().await;
                }
            }
        });
        let prev = self.inner.lock().await.realtime_connect_task.replace(handle);
        abort_join_handle_if_not_current(prev);
    }

    fn maybe_schedule_realtime_reconnect(
        self: &Arc<Self>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if self.voice_config.lock().await.pipeline_mode != VoicePipelineMode::Realtime {
                return;
            }
            let attempt = {
                let mut g = self.inner.lock().await;
                if Self::has_active_realtime_locked(&g)
                    || g.realtime_connecting
                    || g.realtime_connect_task.as_ref().is_some_and(|h| !h.is_finished())
                    || g.realtime_reconnect_task.as_ref().is_some_and(|h| !h.is_finished())
                {
                    return;
                }
                if Self::is_local_opencode_turn_busy_locked(&g) {
                    g.realtime_reconnect_pending = true;
                    info!(
                        "Deferring Realtime WS reconnect until active local turn completes"
                    );
                    return;
                }
                g.realtime_reconnect_pending = false;
                if g.realtime_reconnect_attempts >= MAX_REALTIME_RECONNECT_ATTEMPTS {
                    warn!(
                        attempts = g.realtime_reconnect_attempts,
                        "Realtime WS reconnect limit reached; staying inactive"
                    );
                    return;
                }
                g.realtime_reconnect_attempts += 1;
                g.realtime_reconnect_attempts
            };
            let backoff_ms = 500u64.saturating_mul(1u64 << (attempt - 1).min(4));
            info!(attempt, backoff_ms, "Scheduling Realtime WS reconnect");
            let this = Arc::clone(self);
            let handle = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                let fresh_voice_cfg = this.voice_config.lock().await.clone();
                if fresh_voice_cfg.pipeline_mode != VoicePipelineMode::Realtime {
                    this.inner.lock().await.realtime_reconnect_task = None;
                    return;
                }
                let should_skip = {
                    let mut g = this.inner.lock().await;
                    if Self::has_active_realtime_locked(&g)
                        || g.realtime_connecting
                        || !this.opencode.is_connected()
                    {
                        g.realtime_reconnect_task = None;
                        true
                    } else if Self::is_local_opencode_turn_busy_locked(&g) {
                        g.realtime_reconnect_attempts =
                            g.realtime_reconnect_attempts.saturating_sub(1);
                        g.realtime_reconnect_pending = true;
                        g.realtime_reconnect_task = None;
                        info!(
                            "Deferring scheduled Realtime WS reconnect: local turn active"
                        );
                        true
                    } else {
                        false
                    }
                };
                if should_skip {
                    return;
                }
                let ok = this.prepare_realtime_session(&fresh_voice_cfg).await;
                let should_schedule_idle = {
                    let mut g = this.inner.lock().await;
                    g.realtime_reconnect_task = None;
                    ok && g.state == FsmState::Idle
                        && !g.realtime_turn_active
                        && !g.realtime_local_fallback_active
                };
                if should_schedule_idle {
                    this.schedule_realtime_idle_teardown().await;
                } else if !ok {
                    this.maybe_schedule_realtime_reconnect().await;
                }
            });
            let prev = self.inner.lock().await.realtime_reconnect_task.replace(handle);
            abort_join_handle_if_not_current(prev);
        })
    }

    async fn run_realtime_event_loop(
        self: &Arc<Self>,
        session: Option<Arc<RealtimeWsSession>>,
        mut event_rx: mpsc::UnboundedReceiver<RealtimeEvent>,
        session_gen: u64,
    ) {
        let mut active_clip_id: Option<String> = None;

        while let Some(ev) = event_rx.recv().await {
            match ev {
                RealtimeEvent::Connected => {
                    let stale = {
                        let mut g = self.inner.lock().await;
                        if g.realtime_session_gen != session_gen {
                            true
                        } else {
                            g.realtime_connected = true;
                            g.realtime_connected_at = Some(Instant::now());
                            g.realtime_consecutive_no_response = 0;
                            g.realtime_reconnect_attempts = 0;
                            g.realtime_reconnect_pending = false;
                            false
                        }
                    };
                    if stale {
                        break;
                    }
                    self.state_store
                        .update_voice(|v| v.realtime_status = "connected".to_string());
                }
                RealtimeEvent::UserTranscriptDelta(delta) => {
                    let (stale, arm_followup_wd) = {
                        let mut g = self.inner.lock().await;
                        if g.realtime_session_gen != session_gen {
                            (true, false)
                        } else {
                            let mut arm_wd = false;
                            if g.realtime_turn_active && !g.realtime_local_fallback_active {
                                if !delta.is_empty() {
                                    if g.realtime_user_transcript.is_empty() {
                                        let elapsed_ms = g
                                            .utterance_started_at
                                            .map(|t| t.elapsed().as_millis() as u64);
                                        info!(
                                            turn_seq = g.turn_seq,
                                            elapsed_ms = ?elapsed_ms,
                                            "Realtime WS first UserTranscriptDelta received"
                                        );
                                    }
                                    g.realtime_speech_detected = true;
                                    self.mark_web_live_speech_active(true);
                                    g.realtime_consecutive_no_response = 0;
                                    g.realtime_transcript_activity_at = Some(Instant::now());
                                    if !g.realtime_stale_response_in_flight {
                                        g.realtime_ignore_audio_until = None;
                                        g.realtime_suppress_until_turn_done = false;
                                    }
                                    if g.state == FsmState::FollowUp {
                                        Self::cancel_followup_locked(&mut g);
                                        // Speech recognised by Realtime ASR but missed by the local
                                        // gate: still guard the turn against a stalled reply.
                                        arm_wd = !g.realtime_response_started
                                            && Self::realtime_watchdog_idle_locked(&g);
                                    }
                                }
                                g.realtime_user_transcript.push_str(&delta);
                            }
                            (false, arm_wd)
                        }
                    };
                    if stale {
                        break;
                    }
                    if arm_followup_wd {
                        self.arm_realtime_watchdog(false).await;
                    }
                }
                RealtimeEvent::UserTranscriptDone(text) => {
                    let trimmed = text.trim().to_string();
                    let (stale_session, local_cmd) = {
                        let mut g = self.inner.lock().await;
                        if g.realtime_session_gen != session_gen {
                            (true, None)
                        } else if g.realtime_local_fallback_active {
                            if !trimmed.is_empty() {
                                let elapsed_ms = g
                                    .utterance_started_at
                                    .map(|t| t.elapsed().as_millis() as u64);
                                info!(
                                    turn_seq = g.turn_seq,
                                    elapsed_ms = ?elapsed_ms,
                                    chars = trimmed.chars().count(),
                                    local_fallback_active = true,
                                    "Realtime WS UserTranscriptDone received during local fallback"
                                );
                            }
                            (false, None)
                        } else {
                            if !trimmed.is_empty() {
                                let elapsed_ms = g
                                    .utterance_started_at
                                    .map(|t| t.elapsed().as_millis() as u64);
                                info!(
                                    turn_seq = g.turn_seq,
                                    elapsed_ms = ?elapsed_ms,
                                    chars = trimmed.chars().count(),
                                    local_fallback_active = false,
                                    "Realtime WS UserTranscriptDone received"
                                );
                            }
                            if g.realtime_turn_active && !trimmed.is_empty() {
                                g.realtime_speech_detected = true;
                                self.mark_web_live_speech_active(true);
                                g.realtime_consecutive_no_response = 0;
                                g.realtime_transcript_activity_at = Some(Instant::now());
                                g.realtime_user_transcript_done = true;
                                if !g.realtime_stale_response_in_flight {
                                    g.realtime_ignore_audio_until = None;
                                    g.realtime_suppress_until_turn_done = false;
                                }
                                if g.state == FsmState::FollowUp {
                                    Self::cancel_followup_locked(&mut g);
                                }
                            }
                            let cmd_opt = if (g.realtime_turn_active || g.realtime_response_started)
                                && !g.realtime_local_cmd_handled
                                && !trimmed.is_empty()
                            {
                                if let Some(cmd) = match_local_command(&trimmed) {
                                    if g.realtime_delegation_in_flight
                                        || g.realtime_turn_delegated
                                        || !g.current_turn_tools.is_empty()
                                    {
                                        // Delegation already executed or is executing this command
                                        // via OpenCode MCP; mark handled so neither UserTranscriptDone
                                        // nor AssistantTurnDone fires on_local_media_command again.
                                        g.realtime_local_cmd_handled = true;
                                        None
                                    } else {
                                        Self::clear_realtime_pending_audio_locked(&g);
                                        g.realtime_local_cmd_handled = true;
                                        g.realtime_turn_active = false;
                                        g.realtime_response_started = false;
                                        g.realtime_delegation_in_flight = false;
                                        g.realtime_active_delegation_ids.clear();
                                        g.realtime_delegation_started_at = None;
                                        g.realtime_delegation_completed_at = None;
                                        g.realtime_turn_delegated = false;
                                        g.realtime_proactive_allowed_until = None;
                                        g.realtime_filler_turn = false;
                                        g.pending_delegation_user = None;
                                        g.realtime_user_ts_ms = None;
                                        g.realtime_transcript_activity_at = None;
                                        g.realtime_user_transcript_done = false;
                                        g.current_turn_delegation_ms = None;
                                        g.realtime_pending_audio.clear();
                                        g.realtime_reconnect_attempts = 0;
                                        g.utterance_finalized = true;
                                        g.audio_buffer.clear();
                                        g.realtime_ignore_audio_until = None;
                                        g.realtime_suppress_until_turn_done = false;
                                        g.realtime_stale_response_in_flight = false;
                                        Self::cancel_realtime_watchdog_locked(&mut g);
                                        let cmd_epoch = self.bump_turn_seq_locked(&mut g);
                                        let g_cid = g.active_clip_id.take();
                                        let cid = active_clip_id.take().or(g_cid);
                                        let ann = g.announce_task.take();
                                        Some((cmd, cid, ann, cmd_epoch))
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            (false, cmd_opt)
                        }
                    };
                    if stale_session {
                        break;
                    }
                    if let Some((cmd, cid, ann, cmd_epoch)) = local_cmd {
                        let earcon = cmd.earcon.clone();
                        let action_name = cmd.action.clone();
                        abort_join_handle_if_not_current(ann);
                        if let Some(cid) = cid {
                            self.publish_stream_abort(&cid).await;
                        }
                        let cmd_msg_id = crate::state::new_message_id();
                        let cmd_now_ms = chrono::Utc::now().timestamp_millis();
                        self.state_store.add_transcript_with_meta(
                            Some(cmd_msg_id.clone()),
                            Some(cmd_now_ms),
                            "user",
                            format!("Локальная команда медиа: {trimmed}"),
                            None,
                        );
                        self.record_non_dialogue_message_with_meta(
                            Some(cmd_msg_id),
                            Some(cmd_now_ms),
                            "user",
                            "local_command",
                            "voice_realtime",
                            &trimmed,
                            None,
                        )
                        .await;
                        self.record_non_dialogue_message(
                            "system",
                            "local_command",
                            "voice_realtime",
                            &format!("Локальная команда медиа: {action_name}"),
                            None,
                        )
                        .await;
                        if let Some(cb) = &self.on_local_media_command {
                            let _ = cb(cmd).await;
                        }
                        if let Some(cb) = &self.on_earcon {
                            cb(earcon).await;
                        }
                        self.send_station_stt_end(&trimmed).await;
                        // Stop the active Realtime WS session so Realtime cannot race to invoke
                        // OpenCode MCP and double-execute or speak over the local command.
                        self.shutdown_realtime_inner(None, true, true, true).await;
                        let keep_short_window = {
                            let mut g = self.inner.lock().await;
                            if g.turn_seq != cmd_epoch {
                                None
                            } else {
                                g.session_state.turn_count += 1;
                                g.session_state.consecutive_rejected = 0;
                                g.current_is_local_command = true;
                                g.came_from_followup = false;
                                let is_stop_or_pause =
                                    matches!(action_name.as_str(), "stop" | "pause");
                                if g.session_state.turn_count > 1
                                    && !is_stop_or_pause
                                    && g.policy.mode == DialogueMode::Continuous
                                {
                                    let win = g.policy.follow_up_min_sec.max(3.0);
                                    g.audio_buffer.clear();
                                    g.utterance_finalized = false;
                                    let sid = Uuid::new_v4();
                                    g.session_id = sid;
                                    g.session_state.session_id = sid.to_string();
                                    g.realtime_turn_active = Self::has_active_realtime_locked(&g);
                                    g.realtime_response_started = false;
                                    g.realtime_speech_detected = false;
                                    g.realtime_last_speech_at = None;
                                    g.realtime_transcript_activity_at = None;
                                    g.realtime_user_transcript_done = false;
                                    g.realtime_speech_gate.reset();
                                    g.realtime_user_transcript.clear();
                                    g.realtime_user_recorded = false;
                                    g.realtime_local_cmd_handled = false;
                                    g.utterance_started_at = Some(Instant::now());
                                    g.response_started_at = None;
                                    g.followup_started_at = Some(Instant::now());
                                    g.followup_window_sec = win;
                                    g.session_state.last_window_sec = win;
                                    self.transition_locked(&mut g, FsmState::FollowUp, None);
                                    self.spawn_followup_timeout_locked(
                                        &mut g,
                                        win,
                                        "Mid-dialogue realtime local command follow-up window timed out",
                                    );
                                    self.sync_dialogue_metrics_locked(&g);
                                    Some(true)
                                } else {
                                    Some(false)
                                }
                            }
                        };
                        match keep_short_window {
                            Some(true) => {
                                self.state_store
                                    .update_station(|s| s.led_state = "listening".to_string());
                                self.state_store
                                    .update_media(|m| m.ducking_active = true);
                                self.reopen_followup_mic_silent_wav().await;
                                self.maybe_schedule_realtime_reconnect().await;
                            }
                            Some(false) => {
                                self.return_to_idle_with_reason(Some(
                                    CloseReason::LocalCommandOneShot,
                                ))
                                .await;
                                self.maybe_schedule_realtime_reconnect().await;
                            }
                            None => {}
                        }
                        break;
                    }
                    let (stale_session2, should_record, rt_turn_id, rt_tier_action) = {
                        let mut g = self.inner.lock().await;
                        if g.realtime_session_gen != session_gen {
                            (true, None, None, None)
                        } else if g.realtime_turn_active
                            && !g.realtime_local_fallback_active
                            && !trimmed.is_empty()
                        {
                            let in_followup = g.came_from_followup || g.state == FsmState::FollowUp;
                            let cls = g.policy.classify_user_utterance(
                                &trimmed,
                                g.session_state.last_assistant_act,
                                in_followup,
                                g.session_state.turn_count,
                            );
                            if in_followup && cls.is_noise_or_filler {
                                g.session_state.consecutive_rejected += 1;
                                let rem = g
                                    .followup_started_at
                                    .map(|s| (g.followup_window_sec - s.elapsed().as_secs_f32()).max(0.0))
                                    .unwrap_or(0.0);
                                if g.session_state.consecutive_rejected == 1 && rem > 2.5 {
                                    Self::clear_realtime_pending_audio_locked(&g);
                                    Self::cancel_realtime_watchdog_locked(&mut g);
                                    g.audio_buffer.clear();
                                    g.realtime_speech_detected = false;
                                    g.realtime_last_speech_at = None;
                                    g.realtime_transcript_activity_at = None;
                                    g.realtime_user_transcript_done = false;
                                    g.realtime_speech_gate.reset();
                                    g.realtime_response_started = false;
                                    g.realtime_user_transcript.clear();
                                    g.realtime_user_recorded = false;
                                    if g.followup_task.is_none() {
                                        self.spawn_followup_timeout_locked(
                                            &mut g,
                                            rem,
                                            "Realtime follow-up window timed out after Tier 2 retry",
                                        );
                                    }
                                    (false, None, None, Some((true, 0u64, None, None, None, None)))
                                } else {
                                    Self::clear_realtime_pending_audio_locked(&g);
                                    g.realtime_turn_active = false;
                                    g.realtime_response_started = false;
                                    g.realtime_speech_detected = false;
                                    g.realtime_last_speech_at = None;
                                    g.realtime_transcript_activity_at = None;
                                    g.realtime_user_transcript_done = false;
                                    g.realtime_speech_gate.reset();
                                    g.realtime_user_transcript.clear();
                                    g.realtime_user_recorded = false;
                                    g.utterance_finalized = true;
                                    g.audio_buffer.clear();
                                    Self::cancel_followup_locked(&mut g);
                                    Self::cancel_realtime_watchdog_locked(&mut g);
                                    let close_epoch = self.bump_turn_seq_locked(&mut g);
                                    g.realtime_suppress_until_turn_done = true;
                                    g.realtime_ignore_audio_until = Some(
                                        Instant::now()
                                            + Duration::from_secs(
                                                REALTIME_CLOSING_SUPPRESS_FALLBACK_SEC,
                                            ),
                                    );
                                    let g_cid = g.active_clip_id.take();
                                    let cid = active_clip_id.take().or(g_cid);
                                    let ann = g.announce_task.take();
                                    (
                                        false,
                                        None,
                                        None,
                                        Some((
                                            false,
                                            close_epoch,
                                            Some(CloseReason::NoiseRejected),
                                            None,
                                            cid,
                                            ann,
                                        )),
                                    )
                                }
                            } else if cls.is_closing {
                                let reason = if cls.act == UserDialogueAct::ClosingExplicit {
                                    CloseReason::ExplicitClosing
                                } else {
                                    CloseReason::SoftClosing
                                };
                                let ack = if cls.is_immediate_stop
                                    || g.policy.closing_ack_mode == ClosingAckMode::Silent
                                {
                                    None
                                } else {
                                    Some(
                                        cls.closing_ack_phrase
                                            .unwrap_or_else(|| "Пожалуйста!".to_string()),
                                    )
                                };
                                Self::clear_realtime_pending_audio_locked(&g);
                                g.realtime_turn_active = false;
                                g.realtime_response_started = false;
                                g.realtime_speech_detected = false;
                                g.realtime_last_speech_at = None;
                                g.realtime_transcript_activity_at = None;
                                g.realtime_user_transcript_done = false;
                                g.realtime_speech_gate.reset();
                                g.realtime_user_transcript.clear();
                                g.realtime_user_recorded = false;
                                g.pending_delegation_user = None;
                                g.realtime_user_ts_ms = None;
                                g.realtime_user_msg_id = None;
                                g.utterance_finalized = true;
                                g.audio_buffer.clear();
                                Self::cancel_followup_locked(&mut g);
                                Self::cancel_realtime_watchdog_locked(&mut g);
                                let close_epoch = self.bump_turn_seq_locked(&mut g);
                                g.realtime_suppress_until_turn_done = true;
                                g.realtime_ignore_audio_until = Some(
                                    Instant::now()
                                        + Duration::from_secs(
                                            REALTIME_CLOSING_SUPPRESS_FALLBACK_SEC,
                                        ),
                                );
                                let g_cid = g.active_clip_id.take();
                                let cid = active_clip_id.take().or(g_cid);
                                let ann = g.announce_task.take();
                                (
                                    false,
                                    None,
                                    None,
                                    Some((false, close_epoch, Some(reason), ack, cid, ann)),
                                )
                            } else {
                                g.session_state.turn_count += 1;
                                g.session_state.consecutive_rejected = 0;
                                g.session_state.last_user_act = Some(cls.act);
                                g.current_user_act = cls.act;
                                g.current_is_local_command = false;
                                g.came_from_followup = false;
                                g.realtime_user_transcript = trimmed.clone();
                                let now_ms = chrono::Utc::now().timestamp_millis();
                                g.realtime_user_ts_ms = Some(now_ms);
                                let uid = g
                                    .realtime_user_msg_id
                                    .get_or_insert_with(crate::state::new_message_id)
                                    .clone();
                                if let Some(ref mut pending) = g.pending_delegation_user {
                                    if pending.user_text.is_empty() {
                                        pending.user_text = trimmed.clone();
                                    }
                                    if pending.user_msg_id.is_none() {
                                        pending.user_msg_id = Some(uid.clone());
                                    }
                                }
                                let was_recorded = g.realtime_user_recorded;
                                g.realtime_user_recorded = true;
                                (
                                    false,
                                    if !was_recorded {
                                        Some((uid, now_ms))
                                    } else {
                                        None
                                    },
                                    Some(format!("rt-turn-{}", g.turn_seq)),
                                    None,
                                )
                            }
                        } else {
                            (false, None, None, None)
                        }
                    };
                    if stale_session2 {
                        break;
                    }
                    if let Some((stay_followup, close_epoch, close_reason, ack_phrase, cid, ann)) =
                        rt_tier_action
                    {
                        if !stay_followup {
                            if matches!(
                                close_reason,
                                Some(CloseReason::ExplicitClosing | CloseReason::SoftClosing)
                            ) {
                                self.record_non_dialogue_message(
                                    "user",
                                    "closing",
                                    "voice_realtime",
                                    &trimmed,
                                    None,
                                )
                                .await;
                            }
                            abort_and_await_if_not_current(ann).await;
                            if let Some(cid) = cid {
                                self.publish_stream_abort(&cid).await;
                            }
                            if let Some(ack) = ack_phrase {
                                self.record_non_dialogue_message(
                                    "assistant",
                                    "closing_ack",
                                    "voice_realtime",
                                    &ack,
                                    None,
                                )
                                .await;
                                let ack_target = self.inner.lock().await.turn_audio_target;
                                let _ = self
                                    .speak_one_shot_for_target(&ack, false, ack_target)
                                    .await;
                            }
                            if self.inner.lock().await.turn_seq == close_epoch {
                                self.return_to_idle_with_reason(close_reason).await;
                                self.schedule_realtime_idle_teardown().await;
                            }
                        }
                        continue;
                    }
                    if let Some((uid, uts)) = should_record {
                        self.state_store.add_transcript_with_meta(
                            Some(uid),
                            Some(uts),
                            "user",
                            &trimmed,
                            None,
                        );
                    }
                    if let Some(tid) = rt_turn_id {
                        self.state_store.ensure_active_turn(&tid, "thinking");
                    }
                }
                RealtimeEvent::AssistantTranscriptDelta(delta) => {
                    let (stale, rt_turn_id) = {
                        let mut g = self.inner.lock().await;
                        if g.realtime_session_gen != session_gen {
                            (true, None)
                        } else {
                            let now = Instant::now();
                            let tid = if g.realtime_local_fallback_active {
                                if !delta.is_empty() {
                                    Self::record_suppressed_realtime_activity_locked(&mut g, now);
                                }
                                None
                            } else if !g.realtime_response_started
                                && Self::is_realtime_audio_suppressed_locked(&mut g, now)
                            {
                                if g.realtime_suppress_until_turn_done && !delta.is_empty() {
                                    Self::record_suppressed_realtime_activity_locked(&mut g, now);
                                }
                                None
                            } else if g.realtime_turn_active
                                || g.realtime_response_started
                                || Self::can_proactive_from_idle_locked(&mut g, now)
                            {
                                g.assistant_full_text.push_str(&delta);
                                Some(format!("rt-turn-{}", g.turn_seq))
                            } else {
                                None
                            };
                            (false, tid)
                        }
                    };
                    if stale {
                        break;
                    }
                    if let Some(tid) = rt_turn_id {
                        self.state_store
                            .append_active_turn_partial_reply(&delta, &tid);
                    }
                }
                RealtimeEvent::AssistantTranscriptDone(text) => {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        let (stale, rt_turn_id) = {
                            let mut g = self.inner.lock().await;
                            if g.realtime_session_gen != session_gen {
                                (true, None)
                            } else {
                                let now = Instant::now();
                                let tid = if g.realtime_local_fallback_active {
                                    Self::record_suppressed_realtime_activity_locked(&mut g, now);
                                    None
                                } else if !g.realtime_response_started
                                    && Self::is_realtime_audio_suppressed_locked(&mut g, now)
                                {
                                    if g.realtime_suppress_until_turn_done {
                                        Self::record_suppressed_realtime_activity_locked(
                                            &mut g,
                                            now,
                                        );
                                    }
                                    None
                                } else if g.realtime_turn_active
                                    || g.realtime_response_started
                                    || Self::can_proactive_from_idle_locked(&mut g, now)
                                {
                                    g.assistant_full_text = trimmed.to_string();
                                    Some(format!("rt-turn-{}", g.turn_seq))
                                } else {
                                    None
                                };
                                (false, tid)
                            }
                        };
                        if stale {
                            break;
                        }
                        if let Some(tid) = rt_turn_id {
                            self.state_store
                                .set_active_turn_partial_reply(trimmed, &tid);
                        }
                    }
                }
                RealtimeEvent::AssistantAudioChunk { pcm16_24k, peak } => {
                    enum AudioAction {
                        StaleSession,
                        Skip,
                        StartStream {
                            epoch: u64,
                            user_text_to_record: Option<(String, String, i64)>,
                            expect_follow_up: bool,
                            proactive_from_idle: bool,
                            target: ResponseAudioTarget,
                        },
                        PushChunk(String),
                    }

                    let action = {
                        let mut g = self.inner.lock().await;
                        if g.realtime_session_gen != session_gen {
                            AudioAction::StaleSession
                        } else if g.realtime_local_fallback_active {
                            if peak >= NON_SILENCE_PEAK_THRESHOLD {
                                Self::record_suppressed_realtime_activity_locked(
                                    &mut g,
                                    Instant::now(),
                                );
                            }
                            AudioAction::Skip
                        } else if !g.realtime_response_started {
                            let now = Instant::now();
                            let suppressed =
                                Self::is_realtime_audio_suppressed_locked(&mut g, now);
                            if suppressed
                                && g.realtime_suppress_until_turn_done
                                && peak >= NON_SILENCE_PEAK_THRESHOLD
                            {
                                Self::record_suppressed_realtime_activity_locked(&mut g, now);
                            }
                            let can_start = g.realtime_turn_active
                                || Self::can_proactive_from_idle_locked(&mut g, now);
                            let proactive_from_idle =
                                !g.realtime_turn_active && g.state == FsmState::Idle;
                            let target = if proactive_from_idle {
                                Self::resolve_deferred_audio_target_locked(
                                    &g,
                                    g.realtime_delegation_target,
                                )
                            } else {
                                g.turn_audio_target
                            };
                            let target_deliverable = Self::can_deliver_audio_locked(&g, target);
                            if peak >= NON_SILENCE_PEAK_THRESHOLD {
                                g.realtime_consecutive_no_response = 0;
                            }
                            if suppressed
                                || !can_start
                                || !target_deliverable
                                || peak < NON_SILENCE_PEAK_THRESHOLD
                            {
                                AudioAction::Skip
                            } else {
                                Self::clear_realtime_pending_audio_locked(&g);
                                g.realtime_ignore_audio_until = None;
                                g.realtime_suppress_until_turn_done = false;
                                g.realtime_stale_response_in_flight = false;
                                if proactive_from_idle {
                                    if !g.realtime_delegation_in_flight {
                                        g.realtime_proactive_allowed_until = None;
                                    }
                                    g.turn_audio_target = target;
                                    Self::cancel_realtime_idle_locked(&mut g);
                                    Self::cancel_followup_locked(&mut g);
                                    Self::cancel_realtime_watchdog_locked(&mut g);
                                    self.bump_turn_seq_locked(&mut g);
                                    g.response_started_at = Some(Instant::now());
                                } else {
                                    Self::cancel_realtime_watchdog_locked(&mut g);
                                    if g.response_started_at.is_none() {
                                        g.response_started_at = Some(Instant::now());
                                    }
                                    Self::cancel_followup_locked(&mut g);
                                }
                                g.realtime_filler_turn = g.realtime_delegation_in_flight;
                                g.realtime_response_started = true;
                                g.utterance_finalized = true;
                                g.first_audio_seen = true;
                                let elapsed_ms = g
                                    .utterance_started_at
                                    .map(|t| t.elapsed().as_millis() as u64);
                                let post_delegation_audio_ms = g
                                    .realtime_delegation_completed_at
                                    .take()
                                    .map(|t| t.elapsed().as_millis() as u64);
                                if !proactive_from_idle {
                                    let rt_latency_ms = g
                                        .realtime_last_speech_at
                                        .or(g.utterance_started_at)
                                        .map(|t| t.elapsed().as_secs_f64() * 1000.0);
                                    if rt_latency_ms.is_some() {
                                        self.state_store.set_realtime_turn_latencies(
                                            rt_latency_ms,
                                            g.current_turn_delegation_ms,
                                        );
                                    }
                                }
                                info!(
                                    turn_seq = g.turn_seq,
                                    elapsed_ms = ?elapsed_ms,
                                    proactive_from_idle,
                                    post_delegation_audio_ms = ?post_delegation_audio_ms,
                                    peak,
                                    "Realtime WS first AssistantAudioChunk received"
                                );
                                g.audio_buffer.clear();
                                let user_text_to_record = if !proactive_from_idle
                                    && !g.realtime_user_recorded
                                    && !g.realtime_user_transcript.trim().is_empty()
                                {
                                    g.realtime_user_recorded = true;
                                    let uid = g
                                        .realtime_user_msg_id
                                        .get_or_insert_with(crate::state::new_message_id)
                                        .clone();
                                    let uts = *g
                                        .realtime_user_ts_ms
                                        .get_or_insert_with(|| chrono::Utc::now().timestamp_millis());
                                    Some((g.realtime_user_transcript.trim().to_string(), uid, uts))
                                } else {
                                    None
                                };
                                self.transition_locked(&mut g, FsmState::Speaking, None);
                                let expect_follow_up = if g.realtime_delegation_in_flight
                                    || target != ResponseAudioTarget::Station
                                {
                                    false
                                } else {
                                    g.policy
                                        .decide_realtime_pre_announce(
                                            g.current_user_act,
                                            &g.session_state,
                                            g.current_is_local_command,
                                        )
                                        .should_continue
                                };
                                AudioAction::StartStream {
                                    epoch: g.turn_seq,
                                    user_text_to_record,
                                    expect_follow_up,
                                    proactive_from_idle,
                                    target,
                                }
                            }
                        } else if let Some(cid) = active_clip_id.clone() {
                            AudioAction::PushChunk(cid)
                        } else {
                            AudioAction::Skip
                        }
                    };

                    match action {
                        AudioAction::StaleSession => break,
                        AudioAction::Skip => {}
                        AudioAction::StartStream {
                            epoch,
                            user_text_to_record,
                            expect_follow_up,
                            proactive_from_idle,
                            target,
                        } => {
                            if proactive_from_idle {
                                if target == ResponseAudioTarget::Station {
                                    self.set_ducking(true).await;
                                }
                            } else {
                                if let Some((ut, uid, uts)) = &user_text_to_record {
                                    self.state_store.add_transcript_with_meta(
                                        Some(uid.clone()),
                                        Some(*uts),
                                        "user",
                                        ut,
                                        None,
                                    );
                                }
                                self.send_station_stt_end(
                                    user_text_to_record
                                        .as_ref()
                                        .map(|(ut, _, _)| ut.as_str())
                                        .unwrap_or(""),
                                )
                                .await;
                            }
                            let Some((cid, url, web_done_rx)) = self
                                .publish_stream_start_for_target(
                                    REALTIME_STREAM_SAMPLE_RATE,
                                    target,
                                )
                                .await
                            else {
                                let should_idle = {
                                    let g = self.inner.lock().await;
                                    g.turn_seq == epoch && g.state == FsmState::Speaking
                                };
                                if should_idle {
                                    self.return_to_idle().await;
                                }
                                continue;
                            };
                            {
                                let mut g = self.inner.lock().await;
                                if g.turn_seq != epoch {
                                    drop(g);
                                    self.publish_stream_abort(&cid).await;
                                    continue;
                                }
                                g.active_clip_id = Some(cid.clone());
                            }
                            active_clip_id = Some(cid.clone());
                            self.publish_stream_chunk(&cid, pcm16_24k).await;
                            let this = Arc::clone(self);
                            let handle = tokio::spawn(async move {
                                this.dispatch_announce(&url, "", expect_follow_up, epoch, web_done_rx)
                                    .await;
                            });
                            self.inner.lock().await.announce_task = Some(handle);
                        }
                        AudioAction::PushChunk(cid) => {
                            self.publish_stream_chunk(&cid, pcm16_24k).await;
                        }
                    }
                }
                RealtimeEvent::DelegationStarted { step_id } => {
                    let (stale, tid) = {
                        let mut g = self.inner.lock().await;
                        if g.realtime_session_gen != session_gen {
                            (true, None)
                        } else {
                            let now = Instant::now();
                            if g.realtime_local_fallback_active {
                                Self::record_suppressed_realtime_activity_locked(&mut g, now);
                                (false, None)
                            } else if !g.realtime_response_started
                                && Self::is_realtime_audio_suppressed_locked(&mut g, now)
                            {
                                if g.realtime_suppress_until_turn_done {
                                    Self::record_suppressed_realtime_activity_locked(&mut g, now);
                                }
                                (false, None)
                            } else {
                                let elapsed_ms = g
                                    .utterance_started_at
                                    .map(|t| t.elapsed().as_millis() as u64);
                                info!(
                                    turn_seq = g.turn_seq,
                                    step_id = %step_id,
                                    elapsed_ms = ?elapsed_ms,
                                    "Realtime WS DelegationStarted received"
                                );
                                g.realtime_active_delegation_ids.insert(step_id);
                                g.realtime_delegation_in_flight = true;
                                if g.realtime_response_started || g.state == FsmState::Speaking {
                                    g.realtime_filler_turn = true;
                                }
                                let turn_id = format!("rt-turn-{}", g.turn_seq);
                                if g.pending_delegation_user.is_none() {
                                    g.pending_delegation_user = Some(PendingDelegationTurn {
                                        user_text: g.realtime_user_transcript.trim().to_string(),
                                        turn_id: turn_id.clone(),
                                        user_created_at_ms: g
                                            .realtime_user_ts_ms
                                            .unwrap_or_else(|| chrono::Utc::now().timestamp_millis()),
                                        user_msg_id: g.realtime_user_msg_id.clone(),
                                    });
                                }
                                g.voice_thread_compact_turn_pending = false;
                                g.realtime_consecutive_no_response = 0;
                                g.realtime_delegation_target = g.turn_audio_target;
                                g.realtime_delegation_started_at
                                    .get_or_insert_with(Instant::now);
                                g.realtime_turn_delegated = true;
                                g.realtime_proactive_allowed_until = Some(
                                    now + Duration::from_secs(
                                        REALTIME_PROACTIVE_POST_DELEGATION_WINDOW_SEC,
                                    ),
                                );
                                (false, Some(turn_id))
                            }
                        }
                    };
                    if stale {
                        break;
                    }
                    if let Some(tid) = tid {
                        self.state_store.ensure_active_turn(&tid, "thinking");
                    }
                }
                RealtimeEvent::DelegationFailed { step_id } => {
                    let (stale, should_schedule_maint) = {
                        let mut g = self.inner.lock().await;
                        if g.realtime_session_gen != session_gen {
                            (true, false)
                        } else if !g.realtime_active_delegation_ids.remove(&step_id) {
                            debug!(
                                turn_seq = g.turn_seq,
                                step_id = %step_id,
                                "Ignoring DelegationFailed for unknown or stale step_id"
                            );
                            (false, false)
                        } else if g.realtime_active_delegation_ids.is_empty()
                            && g.active_turn_id.is_none()
                        {
                            warn!(
                                turn_seq = g.turn_seq,
                                step_id = %step_id,
                                was_in_flight = g.realtime_delegation_in_flight,
                                "Realtime WS DelegationFailed received; clearing delegation state"
                            );
                            g.realtime_delegation_in_flight = false;
                            g.realtime_delegation_started_at = None;
                            (false, g.state == FsmState::Idle)
                        } else {
                            debug!(
                                turn_seq = g.turn_seq,
                                step_id = %step_id,
                                remaining_active = g.realtime_active_delegation_ids.len(),
                                active_turn_id = ?g.active_turn_id,
                                "Keeping delegation in-flight after DelegationFailed"
                            );
                            (false, false)
                        }
                    };
                    if stale {
                        break;
                    }
                    if should_schedule_maint {
                        self.schedule_voice_thread_maintenance().await;
                    }
                }
                RealtimeEvent::StepStarted {
                    step_id,
                    kind,
                    label,
                    detail,
                } => {
                    let (stale, tid) = {
                        let mut g = self.inner.lock().await;
                        if g.realtime_session_gen != session_gen {
                            (true, None)
                        } else {
                            let now = Instant::now();
                            if g.realtime_local_fallback_active {
                                Self::record_suppressed_realtime_activity_locked(&mut g, now);
                                (false, None)
                            } else if !g.realtime_response_started
                                && Self::is_realtime_audio_suppressed_locked(&mut g, now)
                            {
                                if g.realtime_suppress_until_turn_done {
                                    Self::record_suppressed_realtime_activity_locked(&mut g, now);
                                }
                                (false, None)
                            } else {
                                (false, Some(format!("rt-turn-{}", g.turn_seq)))
                            }
                        }
                    };
                    if stale {
                        break;
                    }
                    if let Some(tid) = tid {
                        self.state_store.ensure_active_turn(&tid, "thinking");
                        let phase = match kind {
                            ThinkingStepKind::Reasoning => "thinking",
                            ThinkingStepKind::Tool | ThinkingStepKind::Command => "calling_tool",
                            ThinkingStepKind::Approval => "waiting_approval",
                        };
                        self.state_store.upsert_active_turn_step(
                            &step_id,
                            kind,
                            &label,
                            detail,
                            Some(phase),
                        );
                    }
                }
                RealtimeEvent::StepCompleted {
                    step_id,
                    kind,
                    label,
                    detail,
                    is_failed,
                } => {
                    let (stale, suppressed) = {
                        let mut g = self.inner.lock().await;
                        if g.realtime_session_gen != session_gen {
                            (true, true)
                        } else {
                            (
                                false,
                                g.realtime_local_fallback_active
                                    || (!g.realtime_response_started
                                        && Self::is_realtime_audio_suppressed_locked(
                                            &mut g,
                                            Instant::now(),
                                        )),
                            )
                        }
                    };
                    if stale {
                        break;
                    }
                    if !suppressed {
                        self.state_store.complete_active_turn_step(
                            Some(&step_id),
                            Some(kind),
                            Some(&label),
                            detail,
                            is_failed,
                            Some("thinking"),
                        );
                    }
                }
                RealtimeEvent::ReasoningDelta(delta) => {
                    if !delta.is_empty() {
                        let (stale, tid, should_record) = {
                            let mut g = self.inner.lock().await;
                            if g.realtime_session_gen != session_gen {
                                (true, String::new(), false)
                            } else {
                                let now = Instant::now();
                                let suppressed = if g.realtime_local_fallback_active {
                                    Self::record_suppressed_realtime_activity_locked(&mut g, now);
                                    true
                                } else if !g.realtime_response_started
                                    && Self::is_realtime_audio_suppressed_locked(&mut g, now)
                                {
                                    if g.realtime_suppress_until_turn_done {
                                        Self::record_suppressed_realtime_activity_locked(
                                            &mut g,
                                            now,
                                        );
                                    }
                                    true
                                } else {
                                    false
                                };
                                let active = !suppressed
                                    && (g.realtime_turn_active
                                        || g.realtime_response_started
                                        || g.realtime_delegation_in_flight
                                        || Self::can_proactive_from_idle_locked(&mut g, now));
                                if active {
                                    g.current_turn_reasoning.push(delta.clone());
                                }
                                (false, format!("rt-turn-{}", g.turn_seq), active)
                            }
                        };
                        if stale {
                            break;
                        }
                        if should_record {
                            self.state_store.ensure_active_turn(&tid, "thinking");
                            self.state_store.update_active_turn(|t| {
                                if t.phase != "waiting_approval" && t.phase != "responding" {
                                    t.phase = "thinking".to_string();
                                }
                                t.reasoning_text.push_str(&delta);
                                if !t.steps.iter().any(|s| {
                                    s.kind == ThinkingStepKind::Reasoning
                                        && s.status == ThinkingStepStatus::Running
                                }) {
                                    t.steps.push(ThinkingStep {
                                        id: format!("reasoning-{}", t.steps.len() + 1),
                                        kind: ThinkingStepKind::Reasoning,
                                        label: "Обдумывание".to_string(),
                                        detail: None,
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
                                }
                            });
                        }
                    }
                }
                RealtimeEvent::AssistantTurnDone(final_text) => {
                    let (stale_session, finalize) = {
                        let mut g = self.inner.lock().await;
                        if g.realtime_session_gen != session_gen {
                            (true, None)
                        } else {
                            let now = Instant::now();
                            let suppressed = g.realtime_local_fallback_active
                                || (!g.realtime_response_started
                                    && Self::is_realtime_audio_suppressed_locked(&mut g, now));
                            let is_dup_turn_done = !g.realtime_response_started
                                && g.assistant_full_text.trim().is_empty()
                                && !final_text.trim().is_empty()
                                && g.last_realtime_turn_done.as_ref().is_some_and(|(ep, prev)| {
                                    *ep == g.turn_seq && prev == final_text.trim()
                                });
                            if suppressed || is_dup_turn_done {
                                if suppressed && g.realtime_suppress_until_turn_done {
                                    g.realtime_suppress_until_turn_done = false;
                                    g.realtime_ignore_audio_until = None;
                                }
                                if suppressed {
                                    g.realtime_stale_response_in_flight = false;
                                }
                                (false, None)
                            } else if !(g.realtime_response_started
                                || (g.realtime_turn_active && g.state != FsmState::FollowUp)
                                || (Self::can_proactive_from_idle_locked(&mut g, now)
                                    && (!g.assistant_full_text.trim().is_empty()
                                        || !final_text.trim().is_empty())))
                            {
                                (false, None)
                            } else {
                                if !final_text.trim().is_empty() {
                                    g.assistant_full_text = final_text.trim().to_string();
                                }
                                let txt =
                                    std::mem::take(&mut g.assistant_full_text).trim().to_string();
                                if !txt.is_empty() {
                                    g.last_realtime_turn_done = Some((g.turn_seq, txt.clone()));
                                }
                                let rt_user = std::mem::take(&mut g.realtime_user_transcript)
                                    .trim()
                                    .to_string();
                                let rt_user_ts = g.realtime_user_ts_ms.take();
                                let rt_user_msg_id = g.realtime_user_msg_id.take();
                                g.completed_realtime_turn = Some(CompletedTurnContext {
                                    user_transcript: rt_user.clone(),
                                    assistant_transcript: txt.clone(),
                                    turn_epoch: g.turn_seq,
                                });
                                let is_filler_turn = g.realtime_filler_turn
                                    || (g.realtime_turn_active && g.realtime_delegation_in_flight);
                                let rt_turn_id = format!("rt-turn-{}", g.turn_seq);

                                // Bug M4: buffer pre-delegation user transcript during filler turns
                                // and keep accumulated reasoning/tool summaries until the final answer.
                                let (
                                    effective_user_text,
                                    effective_user_ts_ms,
                                    effective_user_msg_id,
                                    effective_turn_id,
                                    rt_reasoning,
                                    rt_tools,
                                ) = if is_filler_turn {
                                    let ts = rt_user_ts
                                        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
                                    match g.pending_delegation_user.as_mut() {
                                        Some(pending) => {
                                            if pending.user_text.is_empty() && !rt_user.is_empty() {
                                                pending.user_text = rt_user.clone();
                                                pending.user_created_at_ms = ts;
                                            }
                                            if pending.user_msg_id.is_none() {
                                                pending.user_msg_id = rt_user_msg_id.clone();
                                            }
                                        }
                                        None => {
                                            g.pending_delegation_user = Some(PendingDelegationTurn {
                                                user_text: rt_user.clone(),
                                                turn_id: rt_turn_id.clone(),
                                                user_created_at_ms: ts,
                                                user_msg_id: rt_user_msg_id.clone(),
                                            });
                                        }
                                    }
                                    (
                                        rt_user.clone(),
                                        ts,
                                        rt_user_msg_id,
                                        rt_turn_id.clone(),
                                        Vec::new(),
                                        Vec::new(),
                                    )
                                } else {
                                    let buffered = g.pending_delegation_user.take();
                                    let user_txt = if !rt_user.is_empty() {
                                        rt_user.clone()
                                    } else {
                                        buffered
                                            .as_ref()
                                            .map(|b| b.user_text.clone())
                                            .unwrap_or_default()
                                    };
                                    let user_ts = buffered
                                        .as_ref()
                                        .map(|b| b.user_created_at_ms)
                                        .or(rt_user_ts)
                                        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
                                    let user_mid = buffered
                                        .as_ref()
                                        .and_then(|b| b.user_msg_id.clone())
                                        .or(rt_user_msg_id);
                                    let turn_key = buffered
                                        .map(|b| b.turn_id)
                                        .unwrap_or_else(|| rt_turn_id.clone());
                                    (
                                        user_txt,
                                        user_ts,
                                        user_mid,
                                        turn_key,
                                        std::mem::take(&mut g.current_turn_reasoning),
                                        std::mem::take(&mut g.current_turn_tools),
                                    )
                                };

                                let total_ms = g
                                    .realtime_last_speech_at
                                    .or(g.utterance_started_at)
                                    .or(g.response_started_at)
                                    .map(|t| t.elapsed().as_secs_f64() * 1000.0);
                                let fallback_local_cmd = if !g.realtime_local_cmd_handled
                                    && !is_filler_turn
                                    && rt_tools.is_empty()
                                    && !g.realtime_delegation_in_flight
                                    && !g.realtime_turn_delegated
                                    && !effective_user_text.is_empty()
                                {
                                    if let Some(cmd) = match_local_command(&effective_user_text) {
                                        g.realtime_local_cmd_handled = true;
                                        Some(cmd)
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                };
                                let is_local_cmd_turn =
                                    fallback_local_cmd.is_some() || g.realtime_local_cmd_handled;
                                if !is_filler_turn && !is_local_cmd_turn && !txt.is_empty() {
                                    if let Some(meta) = g.voice_thread_meta.as_mut() {
                                        meta.turn_count = meta.turn_count.saturating_add(1);
                                        meta.turns_since_compact =
                                            meta.turns_since_compact.saturating_add(1);
                                    }
                                }
                                g.realtime_turn_active = false;
                                g.realtime_response_started = false;
                                g.realtime_speech_detected = false;
                                g.realtime_last_speech_at = None;
                                g.realtime_transcript_activity_at = None;
                                g.realtime_user_transcript_done = false;
                                g.realtime_speech_gate.reset();
                                g.realtime_turn_delegated = false;
                                if !g.realtime_delegation_in_flight && !g.realtime_filler_turn {
                                    g.realtime_proactive_allowed_until = None;
                                }
                                Self::cancel_realtime_watchdog_locked(&mut g);
                                let g_cid = g.active_clip_id.take();
                                (
                                    false,
                                    Some((
                                        active_clip_id.take().or(g_cid),
                                        g.announce_task.take(),
                                        txt,
                                        effective_user_text,
                                        effective_user_ts_ms,
                                        effective_user_msg_id,
                                        rt_reasoning,
                                        rt_tools,
                                        total_ms,
                                        effective_turn_id,
                                        fallback_local_cmd,
                                        is_filler_turn,
                                        is_local_cmd_turn,
                                    )),
                                )
                            }
                        }
                    };
                    if stale_session {
                        break;
                    }
                    let Some((
                        cid_to_finish,
                        ann_task,
                        transcript_to_log,
                        rt_user,
                        rt_user_ts_ms,
                        rt_user_msg_id,
                        rt_reasoning,
                        rt_tools,
                        total_ms,
                        rt_turn_id,
                        fallback_local_cmd,
                        is_filler_turn,
                        is_local_cmd_turn,
                    )) = finalize
                    else {
                        continue;
                    };
                    let active_turn_opt = self.state_store.active_turn_snapshot();
                    if !is_filler_turn {
                        self.state_store.clear_active_turn();
                    }
                    if let Some(cmd) = fallback_local_cmd {
                        if let Some(cb) = &self.on_local_media_command {
                            let _ = cb(cmd).await;
                        }
                    }
                    if !transcript_to_log.is_empty() && !is_filler_turn {
                        let now = unix_ms_now();
                        let mut thinking: Vec<ThinkingStep> = active_turn_opt
                            .as_ref()
                            .map(|t| t.steps.clone())
                            .unwrap_or_default();
                        for step in &mut thinking {
                            if step.status == ThinkingStepStatus::Running {
                                step.status = ThinkingStepStatus::Completed;
                                step.finished_at = Some(now);
                                step.duration_ms = Some(now.saturating_sub(step.started_at));
                            }
                        }
                        let reasoning_summary = if !rt_reasoning.is_empty() {
                            Some(rt_reasoning.join("\n\n"))
                        } else {
                            active_turn_opt
                                .as_ref()
                                .map(|t| t.reasoning_text.trim().to_string())
                                .filter(|s| !s.is_empty())
                        };
                        let resolved_turn_id = Some(rt_turn_id.clone());

                        let asst_msg_id = crate::state::new_message_id();
                        let asst_now_ms = chrono::Utc::now().timestamp_millis();

                        // Bug T1 + Bug M4: persist both pure and delegated Realtime turns to SQLite
                        // as one coherent Q&A pair and bump dialogue_turns / transcript_chars / last_user_turn_at_ms.
                        if let Some(db) = self.db() {
                            if let Some(db_thread) = self.ensure_active_db_thread().await {
                                let consolidate_eligible = !is_local_cmd_turn;
                                let msg_kind = if is_local_cmd_turn {
                                    "local_command"
                                } else {
                                    "chat"
                                };
                                let mut total_chars = transcript_to_log.chars().count() as u64;
                                if !rt_user.is_empty() {
                                    total_chars += rt_user.chars().count() as u64;
                                    let user_msg = NewMessage {
                                        id: rt_user_msg_id
                                            .unwrap_or_else(crate::state::new_message_id),
                                        thread_id: db_thread.id.clone(),
                                        turn_id: Some(rt_turn_id.clone()),
                                        role: "user".to_string(),
                                        kind: Some(msg_kind.to_string()),
                                        channel: Some("voice_realtime".to_string()),
                                        content: rt_user.clone(),
                                        reasoning_summary: None,
                                        choices_json: None,
                                        task_ref_json: None,
                                        interrupted: false,
                                        latency_json: None,
                                        created_at_ms: rt_user_ts_ms.min(asst_now_ms),
                                        consolidate_eligible,
                                    };
                                    if let Err(err) = db.insert_message(user_msg, None).await {
                                        warn!("Failed to persist Realtime user message to SQLite: {err}");
                                    }
                                }
                                let latency_json = total_ms.map(|ms| {
                                    serde_json::json!({ "total_ms": (ms * 10.0).round() / 10.0 })
                                        .to_string()
                                });
                                let asst_msg = NewMessage {
                                    id: asst_msg_id.clone(),
                                    thread_id: db_thread.id.clone(),
                                    turn_id: Some(rt_turn_id.clone()),
                                    role: "assistant".to_string(),
                                    kind: Some(msg_kind.to_string()),
                                    channel: Some("voice_realtime".to_string()),
                                    content: transcript_to_log.clone(),
                                    reasoning_summary: reasoning_summary.clone(),
                                    choices_json: None,
                                    task_ref_json: None,
                                    interrupted: false,
                                    latency_json,
                                    created_at_ms: asst_now_ms,
                                    consolidate_eligible,
                                };
                                let bump = if consolidate_eligible {
                                    Some(ThreadCounterBump {
                                        dialogue_turns_delta: 1,
                                        turns_since_compact_delta: 1,
                                        transcript_chars_delta: total_chars,
                                        last_user_turn_at_ms: Some(asst_now_ms),
                                        fallback_title: make_thread_title_preview(&rt_user),
                                    })
                                } else {
                                    None
                                };
                                match db.insert_message(asst_msg, bump).await {
                                    Ok(seq) => {
                                        let _ = db
                                            .attach_turn_tool_calls_to_message(
                                                &db_thread.id,
                                                &rt_turn_id,
                                                seq,
                                            )
                                            .await;
                                        if let Ok(Some(fresh)) = db.get_thread(&db_thread.id).await
                                        {
                                            self.inner.lock().await.active_thread = Some(fresh);
                                        }
                                    }
                                    Err(err) => {
                                        warn!("Failed to persist Realtime assistant message to SQLite: {err}");
                                    }
                                }
                            }
                        }

                        self.state_store.add_assistant_transcript_with_meta(
                            Some(asst_msg_id),
                            Some(asst_now_ms),
                            &transcript_to_log,
                            total_ms,
                            resolved_turn_id,
                            reasoning_summary,
                            thinking,
                            None,
                        );
                        if !is_local_cmd_turn {
                            self.archive_turn_if_enabled(HistoryTurnEntry::now(
                                rt_user,
                                rt_reasoning,
                                rt_tools,
                                &transcript_to_log,
                            ))
                            .await;
                        }
                    }
                    if cid_to_finish.is_none() && ann_task.is_none() {
                        if self.inner.lock().await.state != FsmState::Idle {
                            self.send_station_stt_end("").await;
                        }
                        self.return_to_idle().await;
                    } else {
                        if let Some(cid) = cid_to_finish {
                            self.publish_stream_finish(&cid).await;
                        }
                        if let Some(h) = ann_task {
                            let _ = h.await;
                        }
                    }
                    self.schedule_realtime_idle_teardown().await;
                }
                RealtimeEvent::Error(msg) => {
                    match classify_realtime_error(&msg) {
                        RealtimeErrorKind::Ignorable => {
                            debug!("Ignoring benign Realtime WS protocol error: {msg}");
                            continue;
                        }
                        RealtimeErrorKind::NonFatalTurn => {
                            warn!("Realtime WS non-fatal turn error (keeping WS session alive): {msg}");
                            let outer_cid = active_clip_id.take();
                            let (stale_session, has_active, inner_cid, ann_task) = {
                                let mut g = self.inner.lock().await;
                                if g.realtime_session_gen != session_gen {
                                    (true, false, None, None)
                                } else if g.realtime_local_fallback_active {
                                    (false, false, None, None)
                                } else {
                                    let active = g.realtime_turn_active
                                        || g.realtime_response_started
                                        || g.active_clip_id.is_some();
                                    if !active {
                                        (false, false, None, None)
                                    } else {
                                        Self::clear_realtime_pending_audio_locked(&g);
                                        Self::cancel_realtime_watchdog_locked(&mut g);
                                        self.bump_turn_seq_locked(&mut g);
                                        g.realtime_turn_active = false;
                                        g.realtime_response_started = false;
                                        g.realtime_speech_detected = false;
                                        g.realtime_last_speech_at = None;
                                        g.realtime_transcript_activity_at = None;
                                        g.realtime_user_transcript_done = false;
                                        g.realtime_speech_gate.reset();
                                        g.realtime_audio_frames = 0;
                                        g.realtime_raw_peak = 0;
                                        g.realtime_user_transcript.clear();
                                        g.realtime_user_recorded = false;
                                        g.realtime_local_cmd_handled = false;
                                        g.realtime_delegation_in_flight = false;
                                        g.realtime_active_delegation_ids.clear();
                                        g.realtime_delegation_started_at = None;
                                        g.realtime_delegation_completed_at = None;
                                        g.realtime_turn_delegated = false;
                                        g.realtime_proactive_allowed_until = None;
                                        g.realtime_filler_turn = false;
                                        g.current_turn_delegation_ms = None;
                                        g.audio_buffer.clear();
                                        (
                                            false,
                                            true,
                                            g.active_clip_id.take(),
                                            g.announce_task.take(),
                                        )
                                    }
                                }
                            };
                            if stale_session {
                                break;
                            }
                            if !has_active {
                                if let Some(cid) = outer_cid {
                                    self.publish_stream_abort(&cid).await;
                                }
                                continue;
                            }
                            if let Some(cid) = outer_cid {
                                self.publish_stream_abort(&cid).await;
                                if inner_cid.as_deref() != Some(cid.as_str()) {
                                    if let Some(icid) = inner_cid {
                                        self.publish_stream_abort(&icid).await;
                                    }
                                }
                            } else if let Some(icid) = inner_cid {
                                self.publish_stream_abort(&icid).await;
                            }
                            abort_and_await_if_not_current(ann_task).await;
                            self.state_store.clear_active_turn();
                            self.return_to_idle().await;
                            self.schedule_realtime_idle_teardown().await;
                            continue;
                        }
                        RealtimeErrorKind::Fatal => {}
                    }
                    let outer_cid = active_clip_id.take();
                    let (
                        stale_session,
                        epoch,
                        should_fallback,
                        resp_started,
                        excluded,
                        inner_cid,
                        ann_task,
                    ) = {
                        let mut g = self.inner.lock().await;
                        if g.realtime_session_gen != session_gen {
                            (true, 0, false, false, false, None, None)
                        } else {
                            let ep = g.turn_seq;
                            let fallback = g.realtime_turn_active
                                && !g.realtime_response_started
                                && !g.realtime_local_fallback_active;
                            let started = g.realtime_response_started;
                            Self::cancel_realtime_watchdog_locked(&mut g);
                            if started {
                                self.bump_turn_seq_locked(&mut g);
                                g.realtime_turn_active = false;
                                g.realtime_response_started = false;
                                g.realtime_speech_detected = false;
                                g.realtime_last_speech_at = None;
                                g.realtime_speech_gate.reset();
                                (
                                    false,
                                    ep,
                                    false,
                                    true,
                                    false,
                                    g.active_clip_id.take(),
                                    g.announce_task.take(),
                                )
                            } else {
                                let excl = !fallback
                                    && (g.state == FsmState::AwaitingApproval
                                        || Self::is_local_turn_active_locked(&g));
                                (false, ep, fallback, false, excl, None, None)
                            }
                        }
                    };
                    if stale_session {
                        break;
                    }
                    warn!("Realtime WS fatal session error: {msg}");
                    if let Some(cid) = outer_cid {
                        self.publish_stream_abort(&cid).await;
                        if inner_cid.as_deref() != Some(cid.as_str()) {
                            if let Some(icid) = inner_cid {
                                self.publish_stream_abort(&icid).await;
                            }
                        }
                    } else if let Some(icid) = inner_cid {
                        self.publish_stream_abort(&icid).await;
                    }
                    abort_and_await_if_not_current(ann_task).await;
                    if should_fallback {
                        self.fallback_realtime_to_local(&msg, epoch, true, false)
                            .await;
                    } else {
                        let status = if resp_started
                            && self.voice_config.lock().await.realtime_fallback_local
                        {
                            "fallback"
                        } else {
                            "error"
                        };
                        self.shutdown_realtime_inner(
                            Some((status, &msg)),
                            false,
                            true,
                            !excluded,
                        )
                        .await;
                        if !excluded {
                            self.return_to_idle().await;
                        }
                        if session.is_some() {
                            self.maybe_schedule_realtime_reconnect().await;
                        }
                    }
                    break;
                }
                RealtimeEvent::Closed(reason) => {
                    let msg = reason.unwrap_or_else(|| "realtime closed".to_string());
                    let outer_cid = active_clip_id.take();
                    let (
                        stale_session,
                        epoch,
                        should_fallback,
                        excluded,
                        needs_idle,
                        inner_cid,
                        ann_task,
                    ) = {
                        let mut g = self.inner.lock().await;
                        if g.realtime_session_gen != session_gen {
                            (true, 0, false, false, false, None, None)
                        } else {
                            Self::cancel_realtime_watchdog_locked(&mut g);
                            let fallback = g.realtime_turn_active
                                && !g.realtime_response_started
                                && !g.realtime_local_fallback_active;
                            if fallback {
                                (false, g.turn_seq, true, false, false, None, None)
                            } else {
                                let local_turn_active = Self::is_local_turn_active_locked(&g);
                                let excluded =
                                    g.state == FsmState::AwaitingApproval || local_turn_active;
                                let needs_idle =
                                    !excluded && (g.state != FsmState::Idle || g.ducked);
                                if needs_idle {
                                    let epoch = self.bump_turn_seq_locked(&mut g);
                                    (
                                        false,
                                        epoch,
                                        false,
                                        false,
                                        true,
                                        g.active_clip_id.take(),
                                        g.announce_task.take(),
                                    )
                                } else {
                                    (false, g.turn_seq, false, excluded, false, None, None)
                                }
                            }
                        }
                    };
                    if stale_session {
                        break;
                    }
                    if is_requested_realtime_close(Some(msg.as_str())) {
                        info!(
                            reason = %msg,
                            turn_seq = epoch,
                            "Realtime WS session closed (acknowledged stop)"
                        );
                    } else {
                        warn!(
                            reason = %msg,
                            turn_seq = epoch,
                            fallback_to_local = should_fallback,
                            local_turn_active = excluded,
                            "Realtime WS session closed by server"
                        );
                    }
                    if let Some(cid) = outer_cid {
                        if should_fallback {
                            self.publish_stream_finish(&cid).await;
                        } else {
                            self.publish_stream_abort(&cid).await;
                            if inner_cid.as_deref() != Some(cid.as_str()) {
                                if let Some(icid) = inner_cid {
                                    self.publish_stream_abort(&icid).await;
                                }
                            }
                        }
                    } else if let Some(icid) = inner_cid {
                        self.publish_stream_abort(&icid).await;
                    }
                    if should_fallback {
                        self.fallback_realtime_to_local(&msg, epoch, true, false)
                            .await;
                    } else {
                        abort_and_await_if_not_current(ann_task).await;
                        let same_epoch = !needs_idle || self.inner.lock().await.turn_seq == epoch;
                        self.shutdown_realtime_inner(None, false, true, !excluded && same_epoch)
                            .await;
                        if needs_idle && self.inner.lock().await.turn_seq == epoch {
                            self.return_to_idle().await;
                        }
                        if session.is_some() {
                            self.maybe_schedule_realtime_reconnect().await;
                        }
                    }
                    break;
                }
            }
        }
        let _ = session;
    }

    async fn fallback_realtime_to_local(
        self: &Arc<Self>,
        reason: &str,
        expected_seq: u64,
        from_event_loop: bool,
        preserve_if_connected: bool,
    ) {
        let fallback_enabled = self.voice_config.lock().await.realtime_fallback_local;
        let (raw_audio, should_run, keep_connected_session, session_to_clear) = {
            let mut g = self.inner.lock().await;
            if g.turn_seq != expected_seq || !g.realtime_turn_active || g.realtime_response_started
            {
                return;
            }
            Self::cancel_realtime_watchdog_locked(&mut g);
            g.realtime_turn_active = false;
            g.realtime_response_started = false;
            g.realtime_speech_detected = false;
            g.realtime_last_speech_at = None;
            g.realtime_transcript_activity_at = None;
            g.realtime_user_transcript_done = false;
            g.realtime_speech_gate.reset();
            g.realtime_audio_frames = 0;
            g.realtime_raw_peak = 0;
            g.realtime_user_transcript.clear();
            g.realtime_user_recorded = false;
            g.realtime_local_cmd_handled = false;
            g.realtime_delegation_in_flight = false;
            g.realtime_active_delegation_ids.clear();
            g.realtime_delegation_started_at = None;
            g.realtime_delegation_completed_at = None;
            g.realtime_turn_delegated = false;
            g.realtime_proactive_allowed_until = None;
            g.realtime_filler_turn = false;
            g.current_turn_delegation_ms = None;
            g.utterance_finalized = true;
            let buf = std::mem::take(&mut g.audio_buffer);
            let should_run = fallback_enabled && buf.len() >= 3200;
            let keep_connected = preserve_if_connected
                && g.realtime_connected
                && Self::has_active_realtime_locked(&g);
            let sess = if keep_connected {
                g.realtime_suppress_until_turn_done = true;
                g.realtime_ignore_audio_until = Some(
                    Instant::now() + Duration::from_secs(REALTIME_CLOSING_SUPPRESS_FALLBACK_SEC),
                );
                g.realtime_session.clone()
            } else {
                None
            };
            if should_run {
                g.came_from_followup = g.state == FsmState::FollowUp;
                Self::cancel_followup_locked(&mut g);
                Self::cancel_realtime_idle_locked(&mut g);
                g.realtime_local_fallback_active = true;
                g.response_started_at = Some(Instant::now());
                self.transition_locked(&mut g, FsmState::Thinking, None);
                (buf, true, keep_connected, sess)
            } else {
                g.realtime_local_fallback_active = false;
                (Vec::new(), false, keep_connected, sess)
            }
        };

        if keep_connected_session {
            if let Some(session) = session_to_clear {
                session.clear_pending_audio();
            }
            self.state_store.clear_active_turn();
            self.state_store.update_voice(|v| {
                v.realtime_status = "connected".to_string();
                v.realtime_last_fallback_reason = Some(reason.to_string());
            });
            if should_run {
                warn!(
                    "Falling back to local STT+TTS pipeline while keeping connected Realtime WS session alive: {reason}"
                );
                self.send_station_stt_end("").await;
                self.spawn_process_recorded_audio(raw_audio, expected_seq)
                    .await;
            } else {
                self.return_to_idle().await;
                self.schedule_realtime_idle_teardown().await;
            }
            return;
        }

        let status = if should_run { "fallback" } else { "error" };
        self.shutdown_realtime_inner(Some((status, reason)), !from_event_loop, true, true)
            .await;

        if should_run {
            warn!("Falling back to local STT+TTS pipeline: {reason}");
            self.inner.lock().await.realtime_reconnect_pending = true;
            self.send_station_stt_end("").await;
            self.spawn_process_recorded_audio(raw_audio, expected_seq)
                .await;
        } else {
            self.return_to_idle().await;
            self.maybe_schedule_realtime_reconnect().await;
        }
    }

    async fn schedule_realtime_idle_teardown(self: &Arc<Self>) {
        self.inner.lock().await.realtime_idle_anchor = Instant::now();
        self.schedule_idle_coordinator().await;
    }

    async fn probe_silero_vad(
        ml: &Arc<dyn MlBackend>,
        pcm16: &[u8],
        _vad_threshold: f64,
    ) -> VadProbeResult {
        if pcm16_frame_peak(pcm16) < SILERO_VAD_PROBE_MIN_PEAK {
            return VadProbeResult::NoSpeech;
        }
        let session_id = format!("rt-probe-{}", Uuid::new_v4());
        let probe_fut = async {
            if let Err(err) = ml.vad_reset(&session_id).await {
                debug!("Silero VAD probe reset failed (session={session_id}): {err}");
                return VadProbeResult::Unavailable;
            }
            let mut confirmed = false;
            let mut any_ok = false;
            for chunk in pcm16.chunks(1024) {
                match ml.vad_frame(&session_id, chunk).await {
                    Ok(decision) => {
                        any_ok = true;
                        if matches!(
                            decision.state,
                            VadState::Speaking
                                | VadState::SpeechEnded
                                | VadState::MaxDurationReached
                        ) {
                            confirmed = true;
                            break;
                        }
                    }
                    Err(err) => {
                        debug!("Silero VAD probe frame failed (session={session_id}): {err}");
                        if !any_ok {
                            return VadProbeResult::Unavailable;
                        }
                        break;
                    }
                }
            }
            let _ = ml.vad_reset(&session_id).await;
            if confirmed {
                VadProbeResult::Confirmed
            } else {
                VadProbeResult::NoSpeech
            }
        };
        match tokio::time::timeout(Duration::from_secs(2), probe_fut).await {
            Ok(res) => res,
            Err(_) => {
                debug!("Silero VAD probe timed out after 2s (session={session_id})");
                let _ = tokio::time::timeout(
                    Duration::from_millis(200),
                    ml.vad_reset(&session_id),
                )
                .await;
                VadProbeResult::Unavailable
            }
        }
    }

    async fn arm_realtime_watchdog(self: &Arc<Self>, from_stop: bool) {
        let (
            timeout_sec,
            max_utterance_sec,
            fallback_enabled,
            input_gain,
            agc_max_gain,
            noise_gate_peak,
            vad_threshold,
        ) = {
            let vc = self.voice_config.lock().await;
            (
                vc.vad_no_speech_timeout_sec.clamp(0.05, 60.0),
                vc.vad_max_utterance_sec.clamp(1.0, 120.0),
                vc.realtime_fallback_local,
                vc.realtime_input_gain,
                vc.realtime_agc_max_gain,
                vc.realtime_noise_gate_peak,
                vc.vad_threshold,
            )
        };
        let stall_window = Duration::from_secs_f64(timeout_sec);
        let partial_response_stall =
            stall_window.max(Duration::from_secs(REALTIME_TRANSCRIPT_RESPONSE_STALL_MIN_SEC));
        let done_response_stall = stall_window.max(Duration::from_secs(
            REALTIME_TRANSCRIPT_DONE_RESPONSE_STALL_MIN_SEC,
        ));
        let max_cap = Duration::from_secs_f64(max_utterance_sec);
        let epoch = self.inner.lock().await.turn_seq;
        let this = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let watchdog_started_at = Instant::now();
            tokio::time::sleep(stall_window).await;
            enum WatchdogAction {
                None,
                ReturnIdle {
                    audio_bytes: usize,
                    audio_frames: u64,
                    raw_peak: u16,
                    boosted_peak: u16,
                    vad_confirmed: bool,
                    realtime_connected: bool,
                },
                Fallback {
                    reason: String,
                    audio_bytes: usize,
                    audio_frames: u64,
                    raw_peak: u16,
                    boosted_peak: u16,
                    vad_confirmed: bool,
                    realtime_connected: bool,
                },
            }
            let action = loop {
                enum StepOutcome {
                    Sleep(Duration),
                    ProbeVad {
                        audio: Vec<u8>,
                        audio_bytes: usize,
                        audio_frames: u64,
                        raw_peak: u16,
                        boosted_peak: u16,
                        had_speech_hint: bool,
                        reason_hint: String,
                    },
                    Done(WatchdogAction),
                }

                let step = {
                    let mut g = this.inner.lock().await;
                    let still_waiting = g.turn_seq == epoch
                        && g.realtime_turn_active
                        && !g.realtime_response_started;
                    if !still_waiting {
                        StepOutcome::Done(WatchdogAction::None)
                    } else {
                        let audio_bytes = g.audio_buffer.len();
                        let audio_frames = g.realtime_audio_frames;
                        let has_buffered_audio = audio_bytes >= 3200;
                        let raw_peak = pcm16_frame_peak(&g.audio_buffer).max(g.realtime_raw_peak);
                        let is_web_live = g.web_live_tx.is_some();
                        let effective_noise_gate = if is_web_live {
                            noise_gate_peak.max(250)
                        } else {
                            noise_gate_peak
                        };
                        let vad_probe_min_peak =
                            SILERO_VAD_PROBE_MIN_PEAK.max(effective_noise_gate);
                        let effective_gain = if is_web_live {
                            1.0
                        } else {
                            realtime_effective_gain(
                                raw_peak,
                                input_gain,
                                agc_max_gain,
                                noise_gate_peak,
                            )
                        };
                        let boosted_peak = apply_soft_gain(
                            raw_peak.min(i16::MAX as u16) as i16,
                            effective_gain,
                        )
                        .unsigned_abs();
                        let has_speech = g.realtime_speech_detected
                            || !g.realtime_user_transcript.trim().is_empty();
                        let realtime_connected = g.realtime_connected;

                        if !has_speech {
                            if fallback_enabled
                                && has_buffered_audio
                                && raw_peak >= vad_probe_min_peak
                            {
                                StepOutcome::ProbeVad {
                                    audio: g.audio_buffer.clone(),
                                    audio_bytes,
                                    audio_frames,
                                    raw_peak,
                                    boosted_peak,
                                    had_speech_hint: false,
                                    reason_hint: "realtime_silero_vad_fallback".to_string(),
                                }
                            } else {
                                g.realtime_watchdog_task = None;
                                g.realtime_turn_active = false;
                                g.utterance_finalized = true;
                                g.audio_buffer.clear();
                                StepOutcome::Done(WatchdogAction::ReturnIdle {
                                    audio_bytes,
                                    audio_frames,
                                    raw_peak,
                                    boosted_peak,
                                    vad_confirmed: false,
                                    realtime_connected,
                                })
                            }
                        } else if !from_stop {
                            if !g.realtime_user_transcript.is_empty() {
                                let effective_stall = if g.realtime_user_transcript_done {
                                    done_response_stall
                                } else {
                                    partial_response_stall
                                };
                                let wait = realtime_transcript_response_wait(
                                    Instant::now(),
                                    watchdog_started_at,
                                    g.realtime_transcript_activity_at,
                                    g.realtime_last_speech_at,
                                    max_cap,
                                    effective_stall,
                                );
                                if g.realtime_delegation_in_flight {
                                    // OpenCode is running a delegated task; its lifecycle drives the reply.
                                    g.realtime_watchdog_task = None;
                                    StepOutcome::Done(WatchdogAction::None)
                                } else if let Some(remaining) = wait {
                                    StepOutcome::Sleep(remaining.max(Duration::from_millis(10)))
                                } else {
                                    // Realtime WS heard the user but never started answering.
                                    g.realtime_watchdog_task = None;
                                    let quiet_ms = g
                                        .realtime_transcript_activity_at
                                        .map(|t| t.elapsed().as_millis() as u64);
                                    warn!(
                                        turn_seq = g.turn_seq,
                                        quiet_ms = ?quiet_ms,
                                        transcript_chars = g.realtime_user_transcript.chars().count(),
                                        realtime_connected,
                                        "Realtime WS transcribed the user but sent no response"
                                    );
                                    if fallback_enabled && has_buffered_audio {
                                        StepOutcome::Done(WatchdogAction::Fallback {
                                            reason: REALTIME_TRANSCRIPT_STALL_REASON.to_string(),
                                            audio_bytes,
                                            audio_frames,
                                            raw_peak,
                                            boosted_peak,
                                            vad_confirmed: true,
                                            realtime_connected,
                                        })
                                    } else {
                                        g.realtime_turn_active = false;
                                        g.utterance_finalized = true;
                                        g.audio_buffer.clear();
                                        StepOutcome::Done(WatchdogAction::ReturnIdle {
                                            audio_bytes,
                                            audio_frames,
                                            raw_peak,
                                            boosted_peak,
                                            vad_confirmed: true,
                                            realtime_connected,
                                        })
                                    }
                                }
                            } else {
                                let response_wait_window = if realtime_connected && timeout_sec >= 1.0
                                {
                                    stall_window.max(Duration::from_secs(
                                        REALTIME_CONNECTED_NO_RESPONSE_MIN_SEC,
                                    ))
                                } else {
                                    stall_window
                                };
                                let connected_during_turn =
                                    g.realtime_connected_at.filter(|t| *t >= watchdog_started_at);
                                let last_activity = [g.realtime_last_speech_at, connected_during_turn]
                                    .into_iter()
                                    .flatten()
                                    .max();
                                let since_last_speech = last_activity
                                    .map(|t| t.elapsed())
                                    .unwrap_or(response_wait_window);
                                if since_last_speech < response_wait_window
                                    && watchdog_started_at.elapsed() < max_cap
                                    && matches!(g.state, FsmState::Listening | FsmState::FollowUp)
                                {
                                    StepOutcome::Sleep(
                                        response_wait_window
                                            .saturating_sub(since_last_speech)
                                            .max(Duration::from_millis(10)),
                                    )
                                } else if fallback_enabled && has_buffered_audio {
                                    let reason = if !realtime_connected {
                                        format!(
                                            "Realtime WS not connected before watchdog ({timeout_sec}s)"
                                        )
                                    } else {
                                        "realtime_connected_no_response_timeout".to_string()
                                    };
                                    if raw_peak >= vad_probe_min_peak {
                                        StepOutcome::ProbeVad {
                                            audio: g.audio_buffer.clone(),
                                            audio_bytes,
                                            audio_frames,
                                            raw_peak,
                                            boosted_peak,
                                            had_speech_hint: true,
                                            reason_hint: reason,
                                        }
                                    } else {
                                        g.realtime_watchdog_task = None;
                                        g.realtime_turn_active = false;
                                        g.utterance_finalized = true;
                                        g.audio_buffer.clear();
                                        StepOutcome::Done(WatchdogAction::ReturnIdle {
                                            audio_bytes,
                                            audio_frames,
                                            raw_peak,
                                            boosted_peak,
                                            vad_confirmed: false,
                                            realtime_connected,
                                        })
                                    }
                                } else {
                                    g.realtime_watchdog_task = None;
                                    g.realtime_turn_active = false;
                                    g.utterance_finalized = true;
                                    g.audio_buffer.clear();
                                    StepOutcome::Done(WatchdogAction::ReturnIdle {
                                        audio_bytes,
                                        audio_frames,
                                        raw_peak,
                                        boosted_peak,
                                        vad_confirmed: false,
                                        realtime_connected,
                                    })
                                }
                            }
                        } else if fallback_enabled && has_buffered_audio {
                            let reason = if !realtime_connected {
                                format!(
                                    "Realtime WS not connected before watchdog ({timeout_sec}s)"
                                )
                            } else {
                                format!("Realtime WS response timeout ({timeout_sec}s)")
                            };
                            if raw_peak >= vad_probe_min_peak
                                && g.realtime_user_transcript.trim().is_empty()
                            {
                                StepOutcome::ProbeVad {
                                    audio: g.audio_buffer.clone(),
                                    audio_bytes,
                                    audio_frames,
                                    raw_peak,
                                    boosted_peak,
                                    had_speech_hint: true,
                                    reason_hint: reason,
                                }
                            } else {
                                g.realtime_watchdog_task = None;
                                StepOutcome::Done(WatchdogAction::Fallback {
                                    reason,
                                    audio_bytes,
                                    audio_frames,
                                    raw_peak,
                                    boosted_peak,
                                    vad_confirmed: !g.realtime_user_transcript.trim().is_empty(),
                                    realtime_connected,
                                })
                            }
                        } else {
                            g.realtime_watchdog_task = None;
                            g.realtime_turn_active = false;
                            g.utterance_finalized = true;
                            g.audio_buffer.clear();
                            StepOutcome::Done(WatchdogAction::ReturnIdle {
                                audio_bytes,
                                audio_frames,
                                raw_peak,
                                boosted_peak,
                                vad_confirmed: false,
                                realtime_connected,
                            })
                        }
                    }
                };

                match step {
                    StepOutcome::Sleep(dur) => {
                        tokio::time::sleep(dur).await;
                    }
                    StepOutcome::ProbeVad {
                        audio,
                        audio_bytes,
                        audio_frames,
                        raw_peak,
                        boosted_peak,
                        had_speech_hint,
                        reason_hint,
                    } => {
                        let vad_res =
                            Self::probe_silero_vad(&this.ml, &audio, vad_threshold).await;
                        let mut g = this.inner.lock().await;
                        if g.turn_seq != epoch
                            || !g.realtime_turn_active
                            || g.realtime_response_started
                        {
                            break WatchdogAction::None;
                        }
                        let realtime_connected = g.realtime_connected;
                        match vad_res {
                            VadProbeResult::Confirmed => {
                                g.realtime_watchdog_task = None;
                                let reason = if !realtime_connected {
                                    format!(
                                        "Realtime WS not connected before watchdog ({timeout_sec}s)"
                                    )
                                } else if had_speech_hint {
                                    reason_hint
                                } else {
                                    "realtime_silero_vad_fallback".to_string()
                                };
                                break WatchdogAction::Fallback {
                                    reason,
                                    audio_bytes,
                                    audio_frames,
                                    raw_peak,
                                    boosted_peak,
                                    vad_confirmed: true,
                                    realtime_connected,
                                };
                            }
                            VadProbeResult::Unavailable if had_speech_hint => {
                                g.realtime_watchdog_task = None;
                                break WatchdogAction::Fallback {
                                    reason: reason_hint,
                                    audio_bytes,
                                    audio_frames,
                                    raw_peak,
                                    boosted_peak,
                                    vad_confirmed: false,
                                    realtime_connected,
                                };
                            }
                            VadProbeResult::NoSpeech | VadProbeResult::Unavailable => {
                                g.realtime_watchdog_task = None;
                                g.realtime_turn_active = false;
                                g.utterance_finalized = true;
                                g.audio_buffer.clear();
                                break WatchdogAction::ReturnIdle {
                                    audio_bytes,
                                    audio_frames,
                                    raw_peak,
                                    boosted_peak,
                                    vad_confirmed: false,
                                    realtime_connected,
                                };
                            }
                        }
                    }
                    StepOutcome::Done(done_action) => break done_action,
                }
            };
            match action {
                WatchdogAction::None => {}
                WatchdogAction::Fallback {
                    reason,
                    audio_bytes,
                    audio_frames,
                    raw_peak,
                    boosted_peak,
                    vad_confirmed,
                    realtime_connected,
                } => {
                    warn!(
                        audio_bytes,
                        audio_frames,
                        raw_peak,
                        boosted_peak,
                        agc_max_gain,
                        vad_confirmed,
                        realtime_connected,
                        "Realtime WS watchdog fired (from_stop={from_stop}, timeout={timeout_sec}s): {reason}; falling back to local STT+TTS"
                    );
                    let mut keep_session = reason != REALTIME_TRANSCRIPT_STALL_REASON;
                    if reason == "realtime_connected_no_response_timeout" {
                        let mut g = this.inner.lock().await;
                        g.realtime_consecutive_no_response =
                            g.realtime_consecutive_no_response.saturating_add(1);
                        if g.realtime_consecutive_no_response >= 2 {
                            warn!(
                                consecutive = g.realtime_consecutive_no_response,
                                "Recycling wedged Realtime WS session after consecutive no-response timeouts"
                            );
                            keep_session = false;
                        }
                    }
                    this.fallback_realtime_to_local(&reason, epoch, false, keep_session)
                        .await;
                }
                WatchdogAction::ReturnIdle {
                    audio_bytes,
                    audio_frames,
                    raw_peak,
                    boosted_peak,
                    vad_confirmed,
                    realtime_connected,
                } => {
                    info!(
                        audio_bytes,
                        audio_frames,
                        raw_peak,
                        boosted_peak,
                        agc_max_gain,
                        vad_confirmed,
                        realtime_connected,
                        "Realtime WS watchdog fired (from_stop={from_stop}, timeout={timeout_sec}s); returning to IDLE without STT fallback"
                    );
                    this.station.send_stt_end("").await;
                    Self::clear_realtime_pending_audio_locked(&*this.inner.lock().await);
                    this.return_to_idle_inner(false).await;
                    this.after_return_to_idle_realtime().await;
                }
            }
        });
        let prev = self.inner.lock().await.realtime_watchdog_task.replace(handle);
        abort_join_handle_if_not_current(prev);
    }
}

struct DetachedRealtimeHandles {
    session: Option<Arc<RealtimeWsSession>>,
    event_task: Option<JoinHandle<()>>,
    connect_task: Option<JoinHandle<()>>,
    reconnect_task: Option<JoinHandle<()>>,
    watchdog_task: Option<JoinHandle<()>>,
}

enum StopAction {
    Noop,
    ReopenApprovalMic,
    Idle,
    Transcribe(Vec<u8>, u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApprovalAnnounceOutcome {
    Announced,
    Stale,
    RetryLater,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VadProbeResult {
    Confirmed,
    NoSpeech,
    Unavailable,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_trim_pcm16_silence_trims_long_watchdog_buffer_and_keeps_quiet_speech() {
        // 6.0 s total @ 16 kHz PCM16: 1.5 s room noise (peak 15) + 0.8 s quiet speech (peak 113) + 3.7 s room noise
        let mut buf = Vec::with_capacity(6 * 32_000);
        for i in 0..24_000 {
            let s: i16 = if i % 2 == 0 { 15 } else { -15 };
            buf.extend_from_slice(&s.to_le_bytes());
        }
        for i in 0..12_800 {
            let s: i16 = ((i as f32 * 0.21).sin() * 113.0).round() as i16;
            buf.extend_from_slice(&s.to_le_bytes());
        }
        for i in 0..59_200 {
            let s: i16 = if i % 2 == 0 { 15 } else { -15 };
            buf.extend_from_slice(&s.to_le_bytes());
        }

        let trimmed = trim_pcm16_silence(&buf);
        // Expected: ~0.25 s pre-roll + 0.8 s speech + 0.30 s post-roll = ~1.35 s (~43_200 bytes)
        assert!(
            trimmed.len() >= 38_000 && trimmed.len() <= 50_000,
            "expected ~43KB trimmed speech, got {} bytes (from {} bytes)",
            trimmed.len(),
            buf.len()
        );
        assert!(pcm16_frame_peak(trimmed) >= 110);
    }

    #[test]
    fn test_realtime_speech_gate_detects_quiet_station2_speech_and_rejects_room_noise() {
        // Quiet Station 2 speech (raw_peak=113) must pass gate with both 48x default and legacy 24x AGC
        let quiet_speech_frame: Vec<u8> = (0..512)
            .flat_map(|i| {
                let s = ((i as f32 * 0.21).sin() * 113.0).round() as i16;
                s.to_le_bytes()
            })
            .collect();
        for agc in [48.0_f32, 24.0_f32] {
            let mut gate = RealtimeSpeechGate::default();
            let mut detected = false;
            for _ in 0..8 {
                if gate.push_frame(&quiet_speech_frame, 3.0, agc, 55) {
                    detected = true;
                }
            }
            assert!(
                detected,
                "quiet Station 2 speech (raw_peak=113) must trigger RealtimeSpeechGate at agc={agc}"
            );
        }

        // Room noise (raw_peak=25 < noise_gate_peak=55) must NOT trigger gate
        let noise_frame: Vec<u8> = (0..512)
            .flat_map(|i| {
                let s: i16 = if i % 2 == 0 { 25 } else { -25 };
                s.to_le_bytes()
            })
            .collect();
        let mut noise_gate = RealtimeSpeechGate::default();
        for _ in 0..20 {
            assert!(!noise_gate.push_frame(&noise_frame, 3.0, 48.0, 55));
        }
    }

    #[tokio::test]
    async fn test_probe_silero_vad_rejects_silence_and_single_frame_spike() {
        use crate::ml_client::{MlReadyzResponse, SttResult, TtsAudio, VadDecision};
        use std::sync::atomic::AtomicUsize;

        struct SpikeMl {
            vad_calls: AtomicUsize,
        }
        #[async_trait]
        impl MlBackend for SpikeMl {
            fn tts_sample_rate(&self) -> u32 {
                24000
            }
            async fn healthz(&self) -> anyhow::Result<bool> {
                Ok(true)
            }
            async fn readyz(&self) -> anyhow::Result<MlReadyzResponse> {
                unreachable!()
            }
            async fn vad_reset(&self, _session_id: &str) -> anyhow::Result<()> {
                Ok(())
            }
            async fn vad_frame(
                &self,
                _session_id: &str,
                _pcm16: &[u8],
            ) -> anyhow::Result<VadDecision> {
                self.vad_calls.fetch_add(1, Ordering::SeqCst);
                // High single-frame probability while state is still WaitingSpeech (min_speech_ms not met)
                Ok(VadDecision {
                    state: VadState::WaitingSpeech,
                    speech_prob: 0.92,
                    should_finalize: false,
                    reason: String::new(),
                })
            }
            async fn stt_transcribe(
                &self,
                _pcm16: &[u8],
                _sr: u32,
            ) -> anyhow::Result<SttResult> {
                unreachable!()
            }
            async fn tts_synthesize(&self, _text: &str) -> anyhow::Result<TtsAudio> {
                unreachable!()
            }
        }

        let ml_impl = Arc::new(SpikeMl {
            vad_calls: AtomicUsize::new(0),
        });
        let ml: Arc<dyn MlBackend> = ml_impl.clone();

        // 1. Pure silence (raw_peak = 7 < SILERO_VAD_PROBE_MIN_PEAK) skips ML calls completely
        let silence: Vec<u8> = 7i16.to_le_bytes().repeat(1600);
        assert_eq!(
            DialogueFsm::probe_silero_vad(&ml, &silence, 0.5).await,
            VadProbeResult::NoSpeech
        );
        assert_eq!(ml_impl.vad_calls.load(Ordering::SeqCst), 0);

        // 2. Single-frame probability spike without VadState::Speaking must NOT confirm speech
        let low_noise: Vec<u8> = 60i16.to_le_bytes().repeat(1600);
        assert_eq!(
            DialogueFsm::probe_silero_vad(&ml, &low_noise, 0.5).await,
            VadProbeResult::NoSpeech
        );
        assert!(ml_impl.vad_calls.load(Ordering::SeqCst) > 0);
    }

    #[test]
    fn test_state_store_set_turn_latencies_clears_stale_fields() {
        let store = StateStore::new(false);
        store.set_turn_latencies(Some(728.4), Some(3138.4), Some(438.4), Some(4874.0));
        let snap1 = store.snapshot(None, None, false);
        assert_eq!(snap1["dialogue"]["latencies"]["stt_ms"], 728.4);
        assert_eq!(snap1["dialogue"]["latencies"]["llm_first_token_ms"], 3138.4);
        assert_eq!(snap1["dialogue"]["latencies"]["tts_chunk_ms"], 438.4);
        assert_eq!(snap1["dialogue"]["latencies"]["total_ms"], 4874.0);

        // Subsequent TTS chunk updates tts_chunk_ms while preserving turn fields
        store.record_tts_chunk_latency(215.67);
        let snap_chunk = store.snapshot(None, None, false);
        assert_eq!(snap_chunk["dialogue"]["latencies"]["tts_chunk_ms"], 215.7);
        assert_eq!(snap_chunk["dialogue"]["latencies"]["tts_first_audio_ms"], 438.4);

        // Realtime turn replaces total_ms and clears stale local STT/LLM/TTS fields
        store.set_turn_latencies(None, None, None, Some(1120.6));
        let snap2 = store.snapshot(None, None, false);
        assert!(snap2["dialogue"]["latencies"]["stt_ms"].is_null());
        assert!(snap2["dialogue"]["latencies"]["llm_first_token_ms"].is_null());
        assert!(snap2["dialogue"]["latencies"]["tts_first_audio_ms"].is_null());
        assert!(snap2["dialogue"]["latencies"]["tts_chunk_ms"].is_null());
        assert_eq!(snap2["dialogue"]["latencies"]["total_ms"], 1120.6);
    }

    #[tokio::test]
    async fn test_tts_normalization_modes_apply_to_tts_chunker_and_chat() {
        use crate::ml_client::{MlReadyzResponse, SttResult, TtsAudio, VadDecision};

        struct CaptureTtsMl {
            spoken: tokio::sync::Mutex<Vec<String>>,
        }
        #[async_trait]
        impl MlBackend for CaptureTtsMl {
            fn tts_sample_rate(&self) -> u32 {
                24000
            }
            async fn healthz(&self) -> anyhow::Result<bool> {
                Ok(true)
            }
            async fn readyz(&self) -> anyhow::Result<MlReadyzResponse> {
                unreachable!()
            }
            async fn vad_reset(&self, _session_id: &str) -> anyhow::Result<()> {
                Ok(())
            }
            async fn vad_frame(
                &self,
                _session_id: &str,
                _pcm16: &[u8],
            ) -> anyhow::Result<VadDecision> {
                unreachable!()
            }
            async fn stt_transcribe(
                &self,
                _pcm16: &[u8],
                _sr: u32,
            ) -> anyhow::Result<SttResult> {
                unreachable!()
            }
            async fn tts_synthesize(&self, text: &str) -> anyhow::Result<TtsAudio> {
                self.spoken.lock().await.push(text.to_string());
                Ok(TtsAudio {
                    pcm16: vec![0; 480],
                    sample_rate: 24000,
                    latency_ms: 1.0,
                    engine: "mock".to_string(),
                })
            }
        }

        let sample = "Температура +25°C и Wi-Fi.";
        let expected_norm = crate::dialogue::tts_normalizer::normalize_for_tts(sample);
        assert_ne!(expected_norm, sample);

        // 1. Chat formatting across all 3 modes
        assert_eq!(
            DialogueFsm::format_assistant_chat_text(sample, TtsNormalizationMode::None),
            sample
        );
        assert_eq!(
            DialogueFsm::format_assistant_chat_text(sample, TtsNormalizationMode::Tts),
            sample
        );
        assert_eq!(
            DialogueFsm::format_assistant_chat_text(sample, TtsNormalizationMode::ChatAndTts),
            expected_norm
        );

        // ChatAndTts preserves fenced code blocks and pipe tables intact for chat display
        // while TTS normalization still strips them.
        let code_reply = "Вот пример:\n```rust\nfn main() {}\n```\nГотово.";
        assert_eq!(
            DialogueFsm::format_assistant_chat_text(code_reply, TtsNormalizationMode::ChatAndTts),
            code_reply
        );
        let table_reply = "Сводка:\n| Параметр | Значение |\n|---|---|\n| Порт | 8099 |";
        assert_eq!(
            DialogueFsm::format_assistant_chat_text(table_reply, TtsNormalizationMode::ChatAndTts),
            table_reply
        );
        assert!(
            !crate::dialogue::tts_normalizer::normalize_for_tts(code_reply).contains("main")
        );
        assert!(
            !crate::dialogue::tts_normalizer::normalize_for_tts(table_reply).contains("Параметр")
        );

        // 2. SentenceChunker respects normalize flag
        let mut raw_chunker = SentenceChunker::default();
        raw_chunker.set_normalize(false);
        let mut raw_out = raw_chunker.feed(sample);
        raw_out.extend(raw_chunker.flush());
        assert_eq!(raw_out.join(" "), sample);

        let mut norm_chunker = SentenceChunker::default();
        norm_chunker.set_normalize(true);
        let mut norm_out = norm_chunker.feed(sample);
        norm_out.extend(norm_chunker.flush());
        assert_eq!(norm_out.join(" "), expected_norm);

        // 3. DialogueFsm live mode switching + synthesize_web_tts
        struct NoopStation;
        #[async_trait]
        impl StationBridge for NoopStation {
            async fn send_run_start(&self) {}
            async fn send_stt_end(&self, _text: &str) {}
            async fn send_run_end(&self) {}
            async fn announce(
                &self,
                _media_url: &str,
                _text: &str,
                _start_conversation: bool,
                _timeout: Duration,
            ) -> bool {
                true
            }
        }

        let ml_impl = Arc::new(CaptureTtsMl {
            spoken: tokio::sync::Mutex::new(Vec::new()),
        });
        let store = StateStore::new(false);
        let opencode = OpenCodeClient::new(
            crate::config::OpenCodeConfig {
                mock_mode: true,
                ..Default::default()
            },
            Some(store.clone()),
            None,
        );
        let srv = crate::http_server::EngramHttpServer::new(
            crate::config::AppConfig::default(),
            store.clone(),
        );
        let clips = srv.clips();
        let fsm = DialogueFsm::new(
            DialogueConfig::default(),
            store,
            ml_impl.clone(),
            opencode,
            Arc::new(NoopStation),
            clips,
            None,
            None,
            None,
            true,
        )
        .await;

        let mut settings = fsm.local_voice_settings().await;
        assert_eq!(settings.tts.normalization, TtsNormalizationMode::Tts);
        fsm.synthesize_web_tts(sample).await.unwrap();

        settings.tts.normalization = TtsNormalizationMode::None;
        assert!(
            !fsm.update_local_voice_settings(&settings).await,
            "changing only normalization must not require ml-worker reload"
        );
        fsm.synthesize_web_tts(sample).await.unwrap();

        settings.tts.normalization = TtsNormalizationMode::ChatAndTts;
        assert!(!fsm.update_local_voice_settings(&settings).await);
        fsm.synthesize_web_tts(sample).await.unwrap();

        let spoken = ml_impl.spoken.lock().await;
        assert_eq!(spoken.len(), 3);
        assert_eq!(spoken[0], expected_norm);
        assert_eq!(spoken[1], sample);
        assert_eq!(spoken[2], expected_norm);
    }

    #[tokio::test]
    async fn local_tts_paths_apply_live_output_gain_relative_to_default_unity() {
        use crate::ml_client::{MlReadyzResponse, SttResult, TtsAudio, VadDecision};

        struct ToneTtsMl;

        #[async_trait]
        impl MlBackend for ToneTtsMl {
            fn tts_sample_rate(&self) -> u32 {
                24_000
            }
            async fn healthz(&self) -> anyhow::Result<bool> {
                Ok(true)
            }
            async fn readyz(&self) -> anyhow::Result<MlReadyzResponse> {
                unreachable!()
            }
            async fn vad_reset(&self, _session_id: &str) -> anyhow::Result<()> {
                Ok(())
            }
            async fn vad_frame(
                &self,
                _session_id: &str,
                _pcm16: &[u8],
            ) -> anyhow::Result<VadDecision> {
                unreachable!()
            }
            async fn stt_transcribe(&self, _pcm16: &[u8], _sr: u32) -> anyhow::Result<SttResult> {
                unreachable!()
            }
            async fn tts_synthesize(&self, _text: &str) -> anyhow::Result<TtsAudio> {
                // Representative raw Supertonic:F2 level (~-25.8 dBFS active RMS) with silence padding.
                let mut samples = vec![0_i16; 120];
                for i in 0..960 {
                    samples.push(((i as f64 * 0.17).sin() * 2376.0).round() as i16);
                }
                samples.extend(std::iter::repeat_n(0_i16, 120));
                let mut pcm16 = Vec::with_capacity(samples.len() * 2);
                for s in samples {
                    pcm16.extend_from_slice(&s.to_le_bytes());
                }
                Ok(TtsAudio {
                    pcm16,
                    sample_rate: 24_000,
                    latency_ms: 5.0,
                    engine: "supertonic:F2".to_string(),
                })
            }
        }

        struct NoopStation;
        #[async_trait]
        impl StationBridge for NoopStation {
            async fn send_run_start(&self) {}
            async fn send_stt_end(&self, _text: &str) {}
            async fn send_run_end(&self) {}
            async fn announce(
                &self,
                _media_url: &str,
                _text: &str,
                _start_conversation: bool,
                _timeout: Duration,
            ) -> bool {
                true
            }
        }

        let store = StateStore::new(false);
        let opencode = OpenCodeClient::new(
            crate::config::OpenCodeConfig {
                mock_mode: true,
                ..Default::default()
            },
            Some(store.clone()),
            None,
        );
        let srv = crate::http_server::EngramHttpServer::new(
            crate::config::AppConfig::default(),
            store.clone(),
        );
        let fsm = DialogueFsm::new(
            DialogueConfig::default(),
            store,
            Arc::new(ToneTtsMl),
            opencode,
            Arc::new(NoopStation),
            srv.clips(),
            None,
            None,
            None,
            true,
        )
        .await;

        let peak_of = |pcm: &[u8]| -> u16 {
            pcm.as_chunks::<2>()
                .0
                .iter()
                .map(|&c| i16::from_le_bytes(c).unsigned_abs())
                .max()
                .unwrap_or(0)
        };

        // Default 3.0 -> active-speech RMS normalized to ~-18 dBFS (~5800 peak for sine)
        fsm.set_realtime_output_gain(3.0).await;
        let web_unity = fsm.synthesize_web_tts("Тест").await.unwrap();
        let stream_unity = fsm.synthesize_with_metrics("Тест").await.unwrap();
        let unity_rms_db =
            20.0 * crate::opencode::realtime_ws::active_speech_rms(&web_unity.pcm16)
                .unwrap()
                .log10();
        assert!(
            (-18.5..=-17.5).contains(&unity_rms_db),
            "expected ~-18 dBFS active RMS at unity, got {unity_rms_db:.2} dBFS"
        );
        assert_eq!(peak_of(&web_unity.pcm16), peak_of(&stream_unity.pcm16));

        // Minimum 0.5 -> ~0.167x attenuation relative to normalized unity
        fsm.set_realtime_output_gain(0.5).await;
        let web_quiet = fsm.synthesize_web_tts("Тест").await.unwrap();
        let stream_quiet = fsm.synthesize_with_metrics("Тест").await.unwrap();
        assert!(peak_of(&web_quiet.pcm16) > 0 && peak_of(&web_quiet.pcm16) < peak_of(&web_unity.pcm16) / 4);
        assert_eq!(peak_of(&web_quiet.pcm16), peak_of(&stream_quiet.pcm16));

        // Maximum 10.0 -> ~3.333x boost above normalized unity with soft tanh ceiling (< full-scale)
        fsm.set_realtime_output_gain(10.0).await;
        let web_loud = fsm.synthesize_web_tts("Тест").await.unwrap();
        let stream_loud = fsm.synthesize_with_metrics("Тест").await.unwrap();
        assert!(peak_of(&web_loud.pcm16) > peak_of(&web_unity.pcm16) * 2);
        assert!(peak_of(&web_loud.pcm16) < 32_767);
        assert_eq!(peak_of(&web_loud.pcm16), peak_of(&stream_loud.pcm16));
    }

    #[tokio::test]
    async fn streaming_tts_pipeline_injects_boundary_silence_without_trailing_pad() {
        use crate::ml_client::{MlReadyzResponse, SttResult, TtsAudio, VadDecision};

        struct FixedChunkMl;
        #[async_trait]
        impl MlBackend for FixedChunkMl {
            fn tts_sample_rate(&self) -> u32 {
                24_000
            }
            async fn healthz(&self) -> anyhow::Result<bool> {
                Ok(true)
            }
            async fn readyz(&self) -> anyhow::Result<MlReadyzResponse> {
                unreachable!()
            }
            async fn vad_reset(&self, _session_id: &str) -> anyhow::Result<()> {
                Ok(())
            }
            async fn vad_frame(&self, _s: &str, _p: &[u8]) -> anyhow::Result<VadDecision> {
                unreachable!()
            }
            async fn stt_transcribe(&self, _p: &[u8], _sr: u32) -> anyhow::Result<SttResult> {
                unreachable!()
            }
            async fn tts_synthesize(&self, _text: &str) -> anyhow::Result<TtsAudio> {
                let mut pcm16 = Vec::with_capacity(200);
                for _ in 0..100 {
                    pcm16.extend_from_slice(&4000_i16.to_le_bytes());
                }
                Ok(TtsAudio {
                    pcm16,
                    sample_rate: 24_000,
                    latency_ms: 1.0,
                    engine: "mock".to_string(),
                })
            }
        }

        struct RecordingPublisher {
            chunks: tokio::sync::Mutex<Vec<Vec<u8>>>,
        }
        #[async_trait]
        impl AudioClipPublisher for RecordingPublisher {
            fn create_static_wav_clip(&self, _pcm16: &[u8], _sr: u32) -> (String, String) {
                ("s1".to_string(), "http://127.0.0.1/s1.wav".to_string())
            }
            fn create_stream_clip(&self, _sr: u32) -> (String, String) {
                ("st1".to_string(), "http://127.0.0.1/st1.wav".to_string())
            }
            async fn push_pcm_chunk(&self, _clip_id: &str, pcm16: Vec<u8>) {
                self.chunks.lock().await.push(pcm16);
            }
            async fn finish_clip(&self, _clip_id: &str) {}
            async fn abort_clip(&self, _clip_id: &str) {}
        }

        struct NoopStation;
        #[async_trait]
        impl StationBridge for NoopStation {
            async fn send_run_start(&self) {}
            async fn send_stt_end(&self, _text: &str) {}
            async fn send_run_end(&self) {}
            async fn announce(&self, _u: &str, _t: &str, _c: bool, _to: Duration) -> bool {
                true
            }
        }

        let store = StateStore::new(false);
        let opencode = OpenCodeClient::new(
            crate::config::OpenCodeConfig {
                mock_mode: true,
                ..Default::default()
            },
            Some(store.clone()),
            None,
        );
        let publisher = Arc::new(RecordingPublisher {
            chunks: tokio::sync::Mutex::new(Vec::new()),
        });
        let fsm = DialogueFsm::new(
            DialogueConfig::default(),
            store,
            Arc::new(FixedChunkMl),
            opencode,
            Arc::new(NoopStation),
            Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
            None,
            None,
            None,
            true,
        )
        .await;

        let epoch = {
            let mut g = fsm.inner.lock().await;
            g.turn_seq += 1;
            g.state = FsmState::Thinking;
            g.turn_audio_target = ResponseAudioTarget::Station;
            g.turn_seq
        };

        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(Some(SpeechChunk {
            text: "Первая часть,".to_string(),
            boundary: BoundaryKind::Clause,
        }))
        .unwrap();
        tx.send(Some(SpeechChunk {
            text: "вторая часть.".to_string(),
            boundary: BoundaryKind::Sentence,
        }))
        .unwrap();
        tx.send(Some(SpeechChunk {
            text: "Вопрос?".to_string(),
            boundary: BoundaryKind::QuestionExclamation,
        }))
        .unwrap();
        tx.send(Some(SpeechChunk {
            text: "Абзац.".to_string(),
            boundary: BoundaryKind::Paragraph,
        }))
        .unwrap();
        tx.send(Some(SpeechChunk {
            text: "Финал.".to_string(),
            boundary: BoundaryKind::Sentence,
        }))
        .unwrap();
        tx.send(None).unwrap();

        Arc::clone(&fsm).run_tts_pipeline(rx, epoch).await;

        let pushed = publisher.chunks.lock().await;
        // 5 speech chunks + 4 inter-chunk silence pads = 9 pushed buffers (NO trailing pad after final chunk)
        assert_eq!(
            pushed.len(),
            9,
            "expected 5 speech + 4 silence chunks, got {}",
            pushed.len()
        );
        assert_eq!(pushed[0].len(), 200);
        assert_eq!(
            pushed[1],
            vec![0u8; BoundaryKind::Clause.silence_pcm16_bytes(24_000)]
        );
        assert_eq!(pushed[2].len(), 200);
        assert_eq!(
            pushed[3],
            vec![0u8; BoundaryKind::Sentence.silence_pcm16_bytes(24_000)]
        );
        assert_eq!(pushed[4].len(), 200);
        assert_eq!(
            pushed[5],
            vec![0u8; BoundaryKind::QuestionExclamation.silence_pcm16_bytes(24_000)]
        );
        assert_eq!(pushed[6].len(), 200);
        assert_eq!(
            pushed[7],
            vec![0u8; BoundaryKind::Paragraph.silence_pcm16_bytes(24_000)]
        );
        assert_eq!(pushed[8].len(), 200);
        assert!(pushed[8].iter().any(|&b| b != 0));
    }

    #[tokio::test]
    async fn streaming_tts_skips_empty_pcm16_chunks_without_leading_or_trailing_silence() {
        use crate::ml_client::{MlReadyzResponse, SttResult, TtsAudio, VadDecision};

        struct SelectiveEmptyMl {
            empty_text: &'static str,
        }
        #[async_trait]
        impl MlBackend for SelectiveEmptyMl {
            fn tts_sample_rate(&self) -> u32 {
                24_000
            }
            async fn healthz(&self) -> anyhow::Result<bool> {
                Ok(true)
            }
            async fn readyz(&self) -> anyhow::Result<MlReadyzResponse> {
                unreachable!()
            }
            async fn vad_reset(&self, _session_id: &str) -> anyhow::Result<()> {
                Ok(())
            }
            async fn vad_frame(&self, _s: &str, _p: &[u8]) -> anyhow::Result<VadDecision> {
                unreachable!()
            }
            async fn stt_transcribe(&self, _p: &[u8], _sr: u32) -> anyhow::Result<SttResult> {
                unreachable!()
            }
            async fn tts_synthesize(&self, text: &str) -> anyhow::Result<TtsAudio> {
                let pcm16 = if text == self.empty_text {
                    Vec::new()
                } else {
                    let mut buf = Vec::with_capacity(200);
                    for _ in 0..100 {
                        buf.extend_from_slice(&4000_i16.to_le_bytes());
                    }
                    buf
                };
                Ok(TtsAudio {
                    pcm16,
                    sample_rate: 24_000,
                    latency_ms: 1.0,
                    engine: "mock".to_string(),
                })
            }
        }

        struct RecordingPublisher {
            chunks: tokio::sync::Mutex<Vec<Vec<u8>>>,
        }
        #[async_trait]
        impl AudioClipPublisher for RecordingPublisher {
            fn create_static_wav_clip(&self, _pcm16: &[u8], _sr: u32) -> (String, String) {
                ("s1".to_string(), "http://127.0.0.1/s1.wav".to_string())
            }
            fn create_stream_clip(&self, _sr: u32) -> (String, String) {
                ("st1".to_string(), "http://127.0.0.1/st1.wav".to_string())
            }
            async fn push_pcm_chunk(&self, _clip_id: &str, pcm16: Vec<u8>) {
                self.chunks.lock().await.push(pcm16);
            }
            async fn finish_clip(&self, _clip_id: &str) {}
            async fn abort_clip(&self, _clip_id: &str) {}
        }

        struct NoopStation;
        #[async_trait]
        impl StationBridge for NoopStation {
            async fn send_run_start(&self) {}
            async fn send_stt_end(&self, _text: &str) {}
            async fn send_run_end(&self) {}
            async fn announce(&self, _u: &str, _t: &str, _c: bool, _to: Duration) -> bool {
                true
            }
        }

        for empty_text in ["пустой", "финал"] {
            let store = StateStore::new(false);
            let opencode = OpenCodeClient::new(
                crate::config::OpenCodeConfig {
                    mock_mode: true,
                    ..Default::default()
                },
                Some(store.clone()),
                None,
            );
            let publisher = Arc::new(RecordingPublisher {
                chunks: tokio::sync::Mutex::new(Vec::new()),
            });
            let fsm = DialogueFsm::new(
                DialogueConfig::default(),
                store,
                Arc::new(SelectiveEmptyMl { empty_text }),
                opencode,
                Arc::new(NoopStation),
                Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
                None,
                None,
                None,
                true,
            )
            .await;

            let epoch = {
                let mut g = fsm.inner.lock().await;
                g.turn_seq += 1;
                g.state = FsmState::Thinking;
                g.turn_audio_target = ResponseAudioTarget::Station;
                g.turn_seq
            };

            let (tx, rx) = mpsc::unbounded_channel();
            tx.send(Some(SpeechChunk {
                text: "пустой".to_string(),
                boundary: BoundaryKind::Sentence,
            }))
            .unwrap();
            tx.send(Some(SpeechChunk {
                text: "финал".to_string(),
                boundary: BoundaryKind::Sentence,
            }))
            .unwrap();
            tx.send(None).unwrap();

            Arc::clone(&fsm).run_tts_pipeline(rx, epoch).await;

            let pushed = publisher.chunks.lock().await;
            assert_eq!(
                pushed.len(),
                1,
                "empty_text={empty_text:?}: expected exactly 1 audio chunk with no leading/trailing silence, got {}",
                pushed.len()
            );
            assert_eq!(pushed[0].len(), 200);
            assert!(pushed[0].iter().any(|&b| b != 0));
        }
    }

    #[tokio::test]
    async fn reset_dialogue_thread_aborts_listening_and_awaiting_approval_and_compaction_reschedules_idle() {
        struct NoopStation;
        #[async_trait]
        impl StationBridge for NoopStation {
            async fn send_run_start(&self) {}
            async fn send_stt_end(&self, _text: &str) {}
            async fn send_run_end(&self) {}
            async fn announce(
                &self,
                _media_url: &str,
                _text: &str,
                _start_conversation: bool,
                _timeout: Duration,
            ) -> bool {
                true
            }
        }

        let dir = tempfile::TempDir::new().unwrap();
        let db = Arc::new(ConversationDb::open(dir.path().join("engram.db")).unwrap());
        let initial_thr = db
            .create_thread(NewThread::new(chrono::Utc::now().timestamp_millis()))
            .await
            .unwrap();

        let store = StateStore::new(false);
        let opencode = OpenCodeClient::new(
            crate::config::OpenCodeConfig {
                mock_mode: true,
                voice_thread_maintenance_idle_sec: 0.0,
                voice_thread_rotate_max_turns: 1,
                ..Default::default()
            },
            Some(store.clone()),
            None,
        );
        opencode.start().await.unwrap();
        let srv = crate::http_server::EngramHttpServer::new(
            crate::config::AppConfig::default(),
            store.clone(),
        );
        let fsm = DialogueFsm::new(
            DialogueConfig::default(),
            store.clone(),
            Arc::new(crate::ml_client::MockMlClient::from_voice_config(
                &crate::config::VoiceConfig::default(),
            )),
            Arc::clone(&opencode),
            Arc::new(NoopStation),
            srv.clips(),
            None,
            None,
            None,
            true,
        )
        .await;
        fsm.configure_db(Arc::clone(&db)).await;

        // 1. Reset while Listening must return to Idle and rotate cleanly.
        {
            let mut g = fsm.inner.lock().await;
            fsm.transition_locked(&mut g, FsmState::Listening, None);
            g.audio_buffer.extend_from_slice(&[1, 2, 3, 4]);
        }
        let thr_after_listen = fsm
            .reset_dialogue_thread("manual_web_reset", true)
            .await
            .unwrap();
        assert_eq!(fsm.state(), FsmState::Idle);
        assert_ne!(thr_after_listen.id, initial_thr.id);
        assert!(fsm.inner.lock().await.audio_buffer.is_empty());

        // 2. Reset while AwaitingApproval must resolve pending approval, return to Idle, and rotate.
        let (approval_rec, mut approval_rx) =
            store.create_approval("run_cmd", "rm -rf /tmp/test", 30.0, None);
        {
            let mut g = fsm.inner.lock().await;
            g.active_approval_id = Some(approval_rec.approval_id.clone());
            fsm.transition_locked(&mut g, FsmState::AwaitingApproval, None);
        }
        let thr_after_appr = fsm
            .reset_dialogue_thread("manual_web_reset", true)
            .await
            .unwrap();
        assert_eq!(fsm.state(), FsmState::Idle);
        assert_ne!(thr_after_appr.id, thr_after_listen.id);
        assert!(fsm.inner.lock().await.active_approval_id.is_none());
        assert_eq!(approval_rx.try_recv().ok(), Some(false));

        // 3. Clearing compaction in record_voice_thread_compacted reschedules the Idle coordinator.
        {
            let mut g = fsm.inner.lock().await;
            g.voice_thread_id = Some("ses-compact".to_string());
            g.voice_thread_meta = Some(VoiceThreadRecord::new(
                "ses-compact",
                chrono::Utc::now().timestamp() - 60,
            ));
            g.voice_thread_compacting = true;
            g.voice_thread_compact_turn_pending = true;
            DialogueFsm::cancel_idle_coordinator_locked(&mut g);
        }
        let gen_before = fsm.inner.lock().await.idle_coordinator_gen;
        fsm.record_voice_thread_compacted("ses-compact").await;
        let gen_after = fsm.inner.lock().await.idle_coordinator_gen;
        assert!(
            gen_after > gen_before,
            "record_voice_thread_compacted must reschedule Idle coordinator (gen {gen_before} -> {gen_after})"
        );

        // 4. Silent web-chat turn shares exact msg_* IDs between StateStore and SQLite AND
        //    schedules Idle coordinator AFTER DB persist so rotate_max_turns=1 triggers immediately.
        let active_before_turn = db.get_active_thread().await.unwrap().unwrap();
        fsm.handle_text_message("Проверь статус датчиков", false)
            .await
            .unwrap();

        // Wait for mock turn completion + immediate post-persist auto-rotation (rotate_max_turns=1).
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut rotated = false;
        while Instant::now() < deadline {
            if let Ok(Some(closed)) = db.get_thread(&active_before_turn.id).await {
                if closed.status == "closed" {
                    assert!(
                        closed
                            .close_reason
                            .as_deref()
                            .unwrap_or("")
                            .starts_with("max_turns: "),
                        "expected max_turns machine-code prefix, got {:?}",
                        closed.close_reason
                    );
                    rotated = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            rotated,
            "on_opencode_turn_completed must schedule Idle coordinator AFTER SQLite persist so rotate_max_turns=1 fires immediately"
        );

        // Verify shared msg_* IDs between StateStore transcript and SQLite messages for that turn.
        let db_msgs = db
            .list_thread_messages(&active_before_turn.id, None, 20)
            .await
            .unwrap()
            .messages;
        let db_ids: Vec<String> = db_msgs.iter().map(|m| m.message.id.clone()).collect();
        assert_eq!(db_ids.len(), 2, "expected user + assistant rows in SQLite");
        let snap = store.snapshot(None, None, false);
        let live_entries = snap["dialogue"]["transcript"].as_array().unwrap();
        let live_ids: Vec<String> = live_entries
            .iter()
            .filter_map(|v| v["id"].as_str().map(str::to_string))
            .collect();
        for id in &db_ids {
            assert!(
                live_ids.contains(id),
                "StateStore transcript IDs {live_ids:?} must share exact SQLite message ID {id}"
            );
        }

        // Auto-rotation must preserve prior messages and append a single "Новый тред" divider
        let fresh_active = db.get_active_thread().await.unwrap().unwrap();
        assert_ne!(fresh_active.id, active_before_turn.id);
        let last_live = live_entries.last().expect("trailing divider");
        assert_eq!(last_live["kind"], "thread_divider");
        assert_eq!(last_live["text"], crate::state::THREAD_DIVIDER_LABEL);
        assert_eq!(
            last_live["id"],
            crate::state::thread_divider_id(&fresh_active.id)
        );

        // Explicit manual reset right after auto-rotation keeps prior messages and does not duplicate dividers
        let after_manual = fsm
            .reset_dialogue_thread("manual_web_reset", true)
            .await
            .unwrap();
        assert_ne!(after_manual.id, fresh_active.id);
        let snap_after_manual = store.snapshot(None, None, false);
        let entries_after_manual = snap_after_manual["dialogue"]["transcript"].as_array().unwrap();
        assert_eq!(
            entries_after_manual.len(),
            live_entries.len(),
            "repeating rotation on an empty thread must not add a duplicate divider"
        );
        assert_eq!(
            entries_after_manual.last().unwrap()["id"],
            crate::state::thread_divider_id(&after_manual.id)
        );
        // Active thread in SQLite stays clean (0 messages -> lean LLM prompt context)
        assert!(
            db.get_recent_messages_for_thread(&after_manual.id, 24)
                .await
                .unwrap()
                .is_empty()
        );

        // Startup hydration across closed threads + empty active thread reproduces history + trailing divider
        let restarted_store = StateStore::new(false);
        let recent_rows = db.get_recent_messages(120).await.unwrap();
        restarted_store.hydrate_transcript_from_db(
            recent_rows,
            Some((after_manual.id.as_str(), after_manual.created_at_ms)),
        );
        let restarted_snap = restarted_store.snapshot(None, None, false);
        let restarted_entries = restarted_snap["dialogue"]["transcript"].as_array().unwrap();
        assert_eq!(restarted_entries.len(), 3);
        assert_eq!(restarted_entries[0]["id"], db_ids[0]);
        assert_eq!(restarted_entries[1]["id"], db_ids[1]);
        assert_eq!(restarted_entries[2]["kind"], "thread_divider");
        assert_eq!(
            restarted_entries[2]["id"],
            crate::state::thread_divider_id(&after_manual.id)
        );

        opencode.stop().await;
    }

    #[tokio::test]
    async fn turn_guard_exempts_waiting_input_and_speaking_and_interrupt_cancels_user_input() {
        struct NoopStation;
        #[async_trait]
        impl StationBridge for NoopStation {
            async fn send_run_start(&self) {}
            async fn send_stt_end(&self, _text: &str) {}
            async fn send_run_end(&self) {}
            async fn announce(&self, _: &str, _: &str, _: bool, _: Duration) -> bool {
                true
            }
        }

        let store = StateStore::new(false);
        let opencode = OpenCodeClient::new(
            crate::config::OpenCodeConfig {
                mock_mode: true,
                ..Default::default()
            },
            Some(store.clone()),
            None,
        );
        let srv = crate::http_server::EngramHttpServer::new(
            crate::config::AppConfig::default(),
            store.clone(),
        );
        let fsm = DialogueFsm::new(
            DialogueConfig::default(),
            store.clone(),
            Arc::new(crate::ml_client::MockMlClient::from_voice_config(
                &crate::config::VoiceConfig::default(),
            )),
            Arc::clone(&opencode),
            Arc::new(NoopStation),
            srv.clips(),
            None,
            None,
            None,
            true,
        )
        .await;

        let epoch = {
            let mut g = fsm.inner.lock().await;
            let ep = fsm.bump_turn_seq_locked(&mut g);
            g.voice_thread_id = Some("ses-guard".to_string());
            g.active_turn_id = Some("trn-guard".to_string());
            g.turn_completed = false;
            g.first_token_seen = false;
            g.first_audio_seen = false;
            g.current_turn_speak = false;
            g.turn_audio_target = ResponseAudioTarget::None;
            fsm.transition_locked(&mut g, FsmState::Thinking, Some("trn-guard".to_string()));
            ep
        };

        // 1. Pending user_input_request exempts the turn past the stall timeout.
        let (req1, _rx1) = store.create_user_input_request("ses-guard", Some("trn-guard".into()), vec![], 60.0);
        let guard = tokio::spawn(Arc::clone(&fsm).run_interactive_turn_guard(
            epoch,
            Duration::from_millis(10),
            Duration::from_millis(50),
        ));
        tokio::time::sleep(Duration::from_millis(90)).await;
        assert_eq!(fsm.state(), FsmState::Thinking);

        // 2. Resolving user input resets the deadline; streaming Speaking is never cut off.
        store.resolve_user_input_request(&req1.request_id, HashMap::new(), false);
        fsm.turn_guard_notify.notify_waiters();
        {
            let mut g = fsm.inner.lock().await;
            g.first_token_seen = true;
            fsm.transition_locked(&mut g, FsmState::Speaking, None);
        }
        tokio::time::sleep(Duration::from_millis(90)).await;
        assert_eq!(fsm.state(), FsmState::Speaking);
        let _ = guard.await;

        // 3. interrupt_active_turn resolves pending user_input_requests for voice_thread_id.
        let (_req2, mut rx2) = store.create_user_input_request("ses-guard", Some("trn-guard".into()), vec![], 60.0);
        assert!(store.has_pending_approval_or_user_input());
        assert!(fsm.interrupt_active_turn().await);
        assert!(!store.has_pending_approval_or_user_input());
        assert_eq!(rx2.try_recv().ok(), Some(HashMap::new()));
    }

    #[tokio::test]
    async fn hold_cue_serializes_with_real_tts_on_station_and_weblive() {
        struct GatedStation {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }
        #[async_trait]
        impl StationBridge for GatedStation {
            async fn send_run_start(&self) {}
            async fn send_stt_end(&self, _text: &str) {}
            async fn send_run_end(&self) {}
            async fn announce(&self, _: &str, _: &str, _: bool, _: Duration) -> bool {
                self.entered.notify_waiters();
                self.release.notified().await;
                true
            }
        }

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let store = StateStore::new(false);
        let opencode = OpenCodeClient::new(
            crate::config::OpenCodeConfig {
                mock_mode: true,
                ..Default::default()
            },
            Some(store.clone()),
            None,
        );
        let srv = crate::http_server::EngramHttpServer::new(
            crate::config::AppConfig::default(),
            store.clone(),
        );
        let fsm = DialogueFsm::new(
            DialogueConfig::default(),
            store.clone(),
            Arc::new(crate::ml_client::MockMlClient::from_voice_config(
                &crate::config::VoiceConfig::default(),
            )),
            Arc::clone(&opencode),
            Arc::new(GatedStation {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            }),
            srv.clips(),
            None,
            None,
            None,
            true,
        )
        .await;

        // 1. Station 2 hold cue registers active_clip_id and gates real TTS until done.
        let epoch1 = {
            let mut g = fsm.inner.lock().await;
            let ep = fsm.bump_turn_seq_locked(&mut g);
            g.turn_completed = false;
            g.first_token_seen = false;
            g.first_audio_seen = false;
            g.active_clip_id = None;
            fsm.transition_locked(&mut g, FsmState::Thinking, Some("trn-hold-1".to_string()));
            ep
        };
        let entered_fut = entered.notified();
        let hold_task = tokio::spawn({
            let f = Arc::clone(&fsm);
            async move {
                f.play_thinking_hold_cue(epoch1, ResponseAudioTarget::Station, Duration::from_secs(2))
                    .await;
            }
        });
        entered_fut.await;
        assert!(
            fsm.inner.lock().await.active_clip_id.is_some(),
            "Station hold cue must register active_clip_id so barge-in can abort it"
        );
        let waiter_done = Arc::new(AtomicBool::new(false));
        let waiter_task = tokio::spawn({
            let f = Arc::clone(&fsm);
            let done = Arc::clone(&waiter_done);
            async move {
                f.wait_for_hold_cue_clear(epoch1).await;
                done.store(true, Ordering::SeqCst);
            }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter_done.load(Ordering::SeqCst));
        release.notify_waiters();
        hold_task.await.unwrap();
        waiter_task.await.unwrap();
        assert!(waiter_done.load(Ordering::SeqCst));
        assert!(fsm.inner.lock().await.active_clip_id.is_none());

        // 2. WebLive hold cue tracks web_playback_done_tx and unblocks real TTS on playback_done.
        let (web_tx, mut web_rx) = mpsc::unbounded_channel();
        let epoch2 = {
            let mut g = fsm.inner.lock().await;
            let ep = fsm.bump_turn_seq_locked(&mut g);
            g.web_live_session_id = Some(42);
            g.web_live_tx = Some(web_tx);
            g.turn_completed = false;
            g.first_token_seen = false;
            g.first_audio_seen = false;
            g.active_clip_id = None;
            fsm.transition_locked(&mut g, FsmState::Thinking, Some("trn-hold-2".to_string()));
            ep
        };
        let hold_web = tokio::spawn({
            let f = Arc::clone(&fsm);
            async move {
                f.play_thinking_hold_cue(
                    epoch2,
                    ResponseAudioTarget::WebLive(42),
                    Duration::from_secs(2),
                )
                .await;
            }
        });
        // Wait for AudioStart, AudioChunk, AudioEnd
        assert!(matches!(web_rx.recv().await, Some(WebVoiceOutEvent::AudioStart { .. })));
        assert!(matches!(web_rx.recv().await, Some(WebVoiceOutEvent::AudioChunk(_))));
        assert!(matches!(web_rx.recv().await, Some(WebVoiceOutEvent::AudioEnd)));
        assert!(fsm.hold_cue_active.load(Ordering::SeqCst));

        let web_waiter_done = Arc::new(AtomicBool::new(false));
        let web_waiter = tokio::spawn({
            let f = Arc::clone(&fsm);
            let done = Arc::clone(&web_waiter_done);
            async move {
                f.wait_for_hold_cue_clear(epoch2).await;
                done.store(true, Ordering::SeqCst);
            }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!web_waiter_done.load(Ordering::SeqCst));

        fsm.notify_web_playback_done(42).await;
        hold_web.await.unwrap();
        web_waiter.await.unwrap();
        assert!(web_waiter_done.load(Ordering::SeqCst));
        assert!(fsm.inner.lock().await.active_clip_id.is_none());
        assert!(
            web_rx.try_recv().is_err(),
            "normal WebLive hold cue completion must not emit spurious AudioAbort"
        );
    }

    #[tokio::test]
    async fn post_grace_wake_word_merge_persists_fresh_db_row_and_keeps_history() {
        use crate::db::ConversationDb;
        use crate::opencode::voice_front::{
            MockFrontResponse, MockVoiceFrontBackend, VoiceFrontBackend, VoiceFrontClient,
        };

        struct NoopStation;
        #[async_trait]
        impl StationBridge for NoopStation {
            async fn send_run_start(&self) {}
            async fn send_stt_end(&self, _text: &str) {}
            async fn send_run_end(&self) {}
            async fn announce(&self, _: &str, _: &str, _: bool, _: Duration) -> bool {
                true
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let db = Arc::new(ConversationDb::open(tmp.path().join("engram.db")).unwrap());
        let store = StateStore::new(false);
        let opencode = OpenCodeClient::new(
            crate::config::OpenCodeConfig {
                mock_mode: true,
                ..Default::default()
            },
            Some(store.clone()),
            None,
        );
        opencode.start().await.unwrap();

        let mut slow_first = MockFrontResponse::text_chunks(["[[D:END]] Не должно прозвучать."]);
        slow_first.chunk_delay = Duration::from_secs(2);
        let mock_vf = MockVoiceFrontBackend::new(vec![
            slow_first,
            MockFrontResponse::text_chunks(["[[D:END]] Погода в Москве плюс двадцать."]),
            MockFrontResponse::text_chunks(["[[D:END]] Дождя сегодня не будет."]),
        ]);
        let vf_client = Arc::new(VoiceFrontClient::new(
            Arc::clone(&mock_vf) as Arc<dyn VoiceFrontBackend>,
            Arc::new(crate::config::OpenCodeConfig::default),
        ));

        let srv = crate::http_server::EngramHttpServer::new(
            crate::config::AppConfig::default(),
            store.clone(),
        );
        let fsm = DialogueFsm::new(
            DialogueConfig::default(),
            store.clone(),
            Arc::new(crate::ml_client::MockMlClient::from_voice_config(
                &crate::config::VoiceConfig::default(),
            )),
            Arc::clone(&opencode),
            Arc::new(NoopStation),
            srv.clips(),
            None,
            None,
            None,
            true,
        )
        .await;
        fsm.configure_db(Arc::clone(&db)).await;
        fsm.set_voice_front(Arc::clone(&vf_client));

        // 1. Start turn 1 with deferred DB insert, then flush the 1.5s grace timer so msg_A is persisted in SQLite.
        fsm.handle_wake_or_start(true).await;
        {
            let mut g = fsm.inner.lock().await;
            g.station_stt_deferred_pending = true;
            g.station_stt_end_sent = false;
        }
        fsm.handle_transcribed_text("Какая погода").await;
        let active_thr = db.get_active_thread().await.unwrap().expect("active thread");
        fsm.flush_deferred_station_stt_end().await;

        let msgs_after_grace = db
            .list_thread_messages(&active_thr.id, None, 20)
            .await
            .unwrap()
            .messages;
        assert_eq!(msgs_after_grace.len(), 1);
        let msg_a_id = msgs_after_grace[0].message.id.clone();

        // 2. Post-grace (>1.5s, <=8s) wake-word barge-in while still in early Thinking (before first audio).
        fsm.handle_wake_or_start(true).await;
        assert_eq!(fsm.state(), FsmState::Listening);

        // 3. User supplies continuation -> merged turn must insert a FRESH SQLite row (no UNIQUE error)
        //    while suppressing msg_A from VoiceFront history.
        fsm.handle_transcribed_text("в Москве сегодня").await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let msgs = db
                .list_thread_messages(&active_thr.id, None, 20)
                .await
                .unwrap()
                .messages;
            if fsm.state() == FsmState::Idle && msgs.iter().any(|m| m.message.role == "assistant") {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        let msgs_after_merge = db
            .list_thread_messages(&active_thr.id, None, 20)
            .await
            .unwrap()
            .messages;
        let merged_user = msgs_after_merge
            .iter()
            .find(|m| m.message.role == "user" && m.message.content == "Какая погода в Москве сегодня")
            .expect("merged user row must be persisted in SQLite without UNIQUE collision");
        assert_ne!(
            merged_user.message.id, msg_a_id,
            "post-grace merge must allocate a fresh SQLite messages.id"
        );

        // 4. Subsequent turn must include the merged user row in recent_history (not self-suppressed)
        //    and omit the superseded msg_A fragment.
        fsm.handle_wake_or_start(true).await;
        fsm.handle_transcribed_text("А дождь будет?").await;
        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if mock_vf.request_count().await >= 3 && fsm.state() == FsmState::Idle {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline2);
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let reqs = mock_vf.requests.lock().await;
        let third_user_contents: Vec<&str> = reqs[2]
            .messages
            .iter()
            .filter(|m| m.role == "user")
            .filter_map(|m| m.content.as_deref())
            .collect();
        assert!(
            third_user_contents.contains(&"Какая погода в Москве сегодня"),
            "merged user row must remain visible in subsequent VoiceFront history: {third_user_contents:?}"
        );
        assert!(
            !third_user_contents.contains(&"Какая погода"),
            "superseded fragment must stay filtered from history: {third_user_contents:?}"
        );
        drop(reqs);

        opencode.stop().await;
    }

    #[tokio::test]
    async fn early_thinking_ignores_sub150ms_spikes_and_no_speech_timeout_preserves_prefix() {
        use crate::ml_client::{MlReadyzResponse, SttResult, TtsAudio, VadDecision};
        use crate::opencode::voice_front::{
            MockFrontResponse, MockVoiceFrontBackend, VoiceFrontBackend, VoiceFrontClient,
        };

        struct ScriptedVadMl {
            decisions: tokio::sync::Mutex<Vec<VadDecision>>,
            stt_text: tokio::sync::Mutex<String>,
        }
        #[async_trait]
        impl MlBackend for ScriptedVadMl {
            fn tts_sample_rate(&self) -> u32 {
                24_000
            }
            async fn healthz(&self) -> anyhow::Result<bool> {
                Ok(true)
            }
            async fn readyz(&self) -> anyhow::Result<MlReadyzResponse> {
                unreachable!()
            }
            async fn vad_reset(&self, _session_id: &str) -> anyhow::Result<()> {
                Ok(())
            }
            async fn vad_frame(
                &self,
                _session_id: &str,
                _pcm16: &[u8],
            ) -> anyhow::Result<VadDecision> {
                let mut q = self.decisions.lock().await;
                if !q.is_empty() {
                    Ok(q.remove(0))
                } else {
                    Ok(VadDecision {
                        state: VadState::WaitingSpeech,
                        speech_prob: 0.0,
                        should_finalize: false,
                        reason: String::new(),
                    })
                }
            }
            async fn stt_transcribe(&self, _pcm16: &[u8], _sr: u32) -> anyhow::Result<SttResult> {
                Ok(SttResult {
                    text: self.stt_text.lock().await.clone(),
                    engine: "mock".to_string(),
                    latency_ms: 5.0,
                    language: "ru".to_string(),
                })
            }
            async fn tts_synthesize(&self, _text: &str) -> anyhow::Result<TtsAudio> {
                Ok(TtsAudio {
                    pcm16: vec![1, 0, 2, 0].repeat(64),
                    sample_rate: 24_000,
                    latency_ms: 5.0,
                    engine: "mock".to_string(),
                })
            }
        }

        struct NoopStation;
        #[async_trait]
        impl StationBridge for NoopStation {
            async fn send_run_start(&self) {}
            async fn send_stt_end(&self, _text: &str) {}
            async fn send_run_end(&self) {}
            async fn announce(&self, _: &str, _: &str, _: bool, _: Duration) -> bool {
                true
            }
        }

        let ml = Arc::new(ScriptedVadMl {
            decisions: tokio::sync::Mutex::new(vec![
                // 1. Utterance #1 finalizes -> enters early Thinking with grace window.
                VadDecision {
                    state: VadState::SpeechEnded,
                    speech_prob: 0.05,
                    should_finalize: true,
                    reason: "silence_end".to_string(),
                },
                // 2. Three short WaitingSpeech high-prob spikes (< 150ms cough/click) must NOT trigger continuation.
                VadDecision {
                    state: VadState::WaitingSpeech,
                    speech_prob: 0.92,
                    should_finalize: false,
                    reason: String::new(),
                },
                VadDecision {
                    state: VadState::WaitingSpeech,
                    speech_prob: 0.91,
                    should_finalize: false,
                    reason: String::new(),
                },
                VadDecision {
                    state: VadState::WaitingSpeech,
                    speech_prob: 0.90,
                    should_finalize: false,
                    reason: String::new(),
                },
                // 3. Confirmed >= 150ms speech (VadState::Speaking) triggers continuation into Listening.
                VadDecision {
                    state: VadState::Speaking,
                    speech_prob: 0.88,
                    should_finalize: false,
                    reason: String::new(),
                },
                // 4. User stays silent in Listening -> NoSpeechTimeout must re-dispatch preserved prefix.
                VadDecision {
                    state: VadState::NoSpeechTimeout,
                    speech_prob: 0.01,
                    should_finalize: true,
                    reason: "no_speech_timeout".to_string(),
                },
            ]),
            stt_text: tokio::sync::Mutex::new("Сколько сейчас времени".to_string()),
        });

        let store = StateStore::new(false);
        let opencode = OpenCodeClient::new(
            crate::config::OpenCodeConfig {
                mock_mode: true,
                ..Default::default()
            },
            Some(store.clone()),
            None,
        );
        opencode.start().await.unwrap();

        let mut slow_first = MockFrontResponse::text_chunks(["[[D:END]] Отменённый ответ."]);
        slow_first.chunk_delay = Duration::from_secs(2);
        let mock_vf = MockVoiceFrontBackend::new(vec![
            slow_first,
            MockFrontResponse::text_chunks(["[[D:END]] Сейчас полдень."]),
        ]);
        let vf_client = Arc::new(VoiceFrontClient::new(
            Arc::clone(&mock_vf) as Arc<dyn VoiceFrontBackend>,
            Arc::new(crate::config::OpenCodeConfig::default),
        ));

        let srv = crate::http_server::EngramHttpServer::new(
            crate::config::AppConfig::default(),
            store.clone(),
        );
        let fsm = DialogueFsm::new(
            DialogueConfig::default(),
            store.clone(),
            Arc::clone(&ml) as Arc<dyn MlBackend>,
            Arc::clone(&opencode),
            Arc::new(NoopStation),
            srv.clips(),
            None,
            None,
            None,
            true,
        )
        .await;
        fsm.set_voice_front(Arc::clone(&vf_client));

        // 1. Initial utterance enters early Thinking.
        fsm.handle_wake_or_start(true).await;
        fsm.handle_audio_frame(&vec![10u8; 4096]).await;
        assert_eq!(fsm.state(), FsmState::Thinking);

        let vf1_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if mock_vf.request_count().await >= 1 {
                break;
            }
            assert!(tokio::time::Instant::now() < vf1_deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // 2. Three high-prob WaitingSpeech frames (cough/click < 150ms) must keep FSM in Thinking.
        for _ in 0..3 {
            fsm.handle_audio_frame(&vec![20u8; 640]).await;
        }
        assert_eq!(
            fsm.state(),
            FsmState::Thinking,
            "WaitingSpeech spikes < 150ms must not abort Thinking into Listening"
        );

        // 3. VadState::Speaking triggers continuation into Listening with preserved prefix.
        fsm.handle_audio_frame(&vec![30u8; 640]).await;
        assert_eq!(fsm.state(), FsmState::Listening);

        // 4. NoSpeechTimeout in Listening must submit the preserved prefix instead of dropping it.
        fsm.handle_audio_frame(&vec![0u8; 640]).await;

        let done_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if mock_vf.request_count().await >= 2 && fsm.state() == FsmState::Idle {
                break;
            }
            assert!(
                tokio::time::Instant::now() < done_deadline,
                "NoSpeechTimeout must re-dispatch preserved prefix and complete (state={:?}, reqs={})",
                fsm.state(),
                mock_vf.request_count().await
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        let reqs = mock_vf.requests.lock().await;
        assert_eq!(reqs.len(), 2);
        assert!(
            reqs[1]
                .messages
                .iter()
                .any(|m| m.role == "user" && m.content.as_deref() == Some("Сколько сейчас времени")),
            "preserved prefix must be re-submitted to VoiceFront on NoSpeechTimeout"
        );
        drop(reqs);

        opencode.stop().await;
    }

    #[tokio::test]
    async fn voice_front_narration_failure_and_empty_never_speak_raw_brain_text() {
        use crate::dialogue::notifications::PendingNotification;
        use crate::ml_client::{MlReadyzResponse, SttResult, TtsAudio, VadDecision};
        use crate::opencode::voice_front::{
            MockFrontResponse, MockVoiceFrontBackend, VoiceFrontBackend, VoiceFrontClient,
        };

        struct RecordingTtsMl {
            spoken: tokio::sync::Mutex<Vec<String>>,
        }
        #[async_trait]
        impl MlBackend for RecordingTtsMl {
            fn tts_sample_rate(&self) -> u32 {
                24_000
            }
            async fn healthz(&self) -> anyhow::Result<bool> {
                Ok(true)
            }
            async fn readyz(&self) -> anyhow::Result<MlReadyzResponse> {
                unreachable!()
            }
            async fn vad_reset(&self, _session_id: &str) -> anyhow::Result<()> {
                Ok(())
            }
            async fn vad_frame(
                &self,
                _session_id: &str,
                _pcm16: &[u8],
            ) -> anyhow::Result<VadDecision> {
                unreachable!()
            }
            async fn stt_transcribe(&self, _pcm16: &[u8], _sr: u32) -> anyhow::Result<SttResult> {
                unreachable!()
            }
            async fn tts_synthesize(&self, text: &str) -> anyhow::Result<TtsAudio> {
                self.spoken.lock().await.push(text.to_string());
                Ok(TtsAudio {
                    pcm16: vec![1, 0, 2, 0].repeat(64),
                    sample_rate: 24_000,
                    latency_ms: 5.0,
                    engine: "mock".to_string(),
                })
            }
        }

        struct NoopStation;
        #[async_trait]
        impl StationBridge for NoopStation {
            async fn send_run_start(&self) {}
            async fn send_stt_end(&self, _text: &str) {}
            async fn send_run_end(&self) {}
            async fn announce(&self, _: &str, _: &str, _: bool, _: Duration) -> bool {
                true
            }
        }

        let ml = Arc::new(RecordingTtsMl {
            spoken: tokio::sync::Mutex::new(Vec::new()),
        });
        let store = StateStore::new(false);
        let opencode = OpenCodeClient::new(
            crate::config::OpenCodeConfig {
                mock_mode: true,
                ..Default::default()
            },
            Some(store.clone()),
            None,
        );
        opencode.start().await.unwrap();

        let mock_vf = MockVoiceFrontBackend::new(vec![
            MockFrontResponse {
                chunks: Vec::new(),
                tool_calls: Vec::new(),
                chunk_delay: Duration::ZERO,
                error: Some("VoiceFront HTTP 503: upstream overloaded".to_string()),
            },
            MockFrontResponse::text_chunks([""]),
        ]);
        let vf_client = Arc::new(VoiceFrontClient::new(
            Arc::clone(&mock_vf) as Arc<dyn VoiceFrontBackend>,
            Arc::new(crate::config::OpenCodeConfig::default),
        ));

        let srv = crate::http_server::EngramHttpServer::new(
            crate::config::AppConfig::default(),
            store.clone(),
        );
        let fsm = DialogueFsm::new(
            DialogueConfig::default(),
            store.clone(),
            Arc::clone(&ml) as Arc<dyn MlBackend>,
            Arc::clone(&opencode),
            Arc::new(NoopStation),
            srv.clips(),
            None,
            None,
            None,
            true,
        )
        .await;
        fsm.set_voice_front(Arc::clone(&vf_client));

        // 1. VoiceFront HTTP error on a worker result containing raw English error text:
        //    TTS must speak safe Russian fallback, NEVER the raw brain summary.
        let raw_brain_summary = "Click failed on #play-button: timeout after 15000ms";
        let item_err = PendingNotification {
            task_id: "t-err-1".to_string(),
            title: "Музыка".to_string(),
            status: "failed".to_string(),
            summary: raw_brain_summary.to_string(),
            priority: 0,
            enqueued_at: Instant::now(),
            audio_target: ResponseAudioTarget::Station,
            ask_user: false,
            is_media_playback: true,
            approval_id: None,
            approval_action: None,
            steps: Vec::new(),
            reasoning_summary: None,
            duration_ms: Some(1200.0),
            source: "worker".to_string(),
        };
        assert!(
            fsm.deliver_background_notification_batch(
                vec![item_err],
                ResponseAudioTarget::Station,
            )
            .await
        );
        let spoken_after_err = ml.spoken.lock().await.clone();
        assert!(
            !spoken_after_err.is_empty(),
            "fallback Russian phrase must be spoken on VoiceFront error"
        );
        for phrase in &spoken_after_err {
            assert!(
                !phrase.contains("Click failed") && !phrase.contains("#play-button"),
                "raw brain summary must NEVER be spoken via TTS: {phrase}"
            );
        }

        // Wait until FSM returns to Idle before delivering the next notification.
        let idle_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while fsm.state() != FsmState::Idle {
            assert!(tokio::time::Instant::now() < idle_deadline);
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        ml.spoken.lock().await.clear();

        // 2. VoiceFront returning empty text on an [ASK_USER] event with raw English question:
        //    TTS must speak safe Russian clarification fallback, NEVER raw question text.
        let raw_question = "Please sign in to YouTube Music in noVNC first";
        let item_ask = PendingNotification {
            task_id: "t-ask-1".to_string(),
            title: "YouTube Music".to_string(),
            status: "completed".to_string(),
            summary: raw_question.to_string(),
            priority: 0,
            enqueued_at: Instant::now(),
            audio_target: ResponseAudioTarget::Station,
            ask_user: true,
            is_media_playback: true,
            approval_id: None,
            approval_action: None,
            steps: Vec::new(),
            reasoning_summary: None,
            duration_ms: Some(900.0),
            source: "worker".to_string(),
        };
        assert!(
            fsm.deliver_background_notification_batch(
                vec![item_ask],
                ResponseAudioTarget::Station,
            )
            .await
        );
        let wait_tts = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if !ml.spoken.lock().await.is_empty() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < wait_tts,
                "empty VoiceFront narration must still speak safe Russian fallback"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let spoken_after_empty = ml.spoken.lock().await.clone();
        for phrase in &spoken_after_empty {
            assert!(
                !phrase.contains("Please sign in") && !phrase.contains("noVNC"),
                "raw [ASK_USER] question must NEVER be spoken verbatim via TTS: {phrase}"
            );
        }

        opencode.stop().await;
    }
}
