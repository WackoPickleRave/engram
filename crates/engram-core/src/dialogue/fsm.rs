use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::opencode::client::{
    describe_started_item, ApprovalDecision, OpenCodeApprovalRequest, OpenCodeClient,
    OpenCodeUserInputRequest, PromptOptions, ThreadTokenUsage,
};
use crate::opencode::realtime_ws::{
    apply_soft_gain, normalize_local_tts_pcm16_in_place, RealtimeEvent, RealtimeWsConfig,
    RealtimeWsSession, DEFAULT_WS_CONNECT_TIMEOUT, NON_SILENCE_PEAK_THRESHOLD,
    REALTIME_STREAM_SAMPLE_RATE,
};
use crate::config::{
    sanitize_realtime_noise_gate_peak, BrowserMusicService, DialogueConfig,
    DialogueRuntimeSettings, MediaPlaybackMode, MediaPlaybackSettings, MemoryConfig, SecretString,
    TtsNormalizationMode, VoiceConfig, VoiceLocalSettings, VoicePipelineMode,
};
use crate::dialogue::chunker::SentenceChunker;
use crate::dialogue::local_commands::{
    classify_approval_utterance, match_local_command, LocalCommandMatch,
};
use crate::dialogue::policy::{
    ChoiceBlockFilter, CloseReason, ClosingAckMode, DialogueContinuationPolicy,
    DialogueDirectiveFilter, DialogueMode, DialogueSessionState, LlmDirective, UserDialogueAct,
};
use crate::dialogue::thread_lifecycle::{
    evaluate_voice_thread_action, VoiceThreadAction, VoiceThreadPolicy,
};
use crate::memory::{
    clear_voice_thread_id, load_profile_instructions, load_voice_thread_record,
    save_voice_thread_record, HistoryArchiver, HistoryTurnEntry, ToolCallSummary,
    VoiceThreadRecord,
};
use crate::ml_client::{MlBackend, VadResetOptions, VadState};
use crate::state::{
    complete_thinking_step, unix_ms_now, ActiveTurnSnapshot, StateStore, ThinkingStep,
    ThinkingStepKind, ThinkingStepStatus, TranscriptChoices,
};

pub const SYSTEM_VOICE_INSTRUCTIONS: &str = "Ты ENGRAM — персональный голосовой ассистент. \
    Отвечай кратко, естественно и по-русски для озвучки вслух: без markdown-таблиц, \
    без markdown-ссылок, без сырых URL и без названий сайтов или источников в квадратных скобках. \
    Формулируй числа, даты, температуру и иностранные названия так, чтобы их было легко и естественно произнести вслух на русском языке, без сырых символов. \
    Долговременная графовая память в Qdrant: если не знаешь ответа, не уверен в контексте, предпочтениях, именах, проектах или прошлых разговорах — ОБЯЗАТЕЛЬНО сначала ищи в памяти через MCP engram-memory-mcp (memory_search / memory_get_node), прежде чем говорить «не знаю» или угадывать. \
    Когда владелец просит запомнить или обновить факт, сохраняй его через memory_upsert в engram-memory-mcp с непустыми tags, смысловыми весами concepts (включая название конкретной игры/сервиса/проекта), минимум одной взвешенной связью в edges к крупной устойчивой теме topic:... (например topic:music, topic:browser, topic:engram, topic:personal, topic:smart-home) и supersedes для устаревших фактов (базовый профиль владельца также хранится в ENGRAM/Profile.md; никогда не сохраняй секреты и токены). \
    Для музыки, радио и управления воспроизведением сначала используй engram-media-mcp (media_search_and_play, media_control, media_now_playing) через Music Assistant. \
    Для подбора музыки по стилю/настроению, поиска похожих треков и справки об исполнителях используй music_explore_style, music_find_similar и music_artist_profile в engram-media-mcp (при широком запросе стиля кратко уточняй направление одним вопросом с 2–3 примерами, если пользователь не попросил сразу включить на твой вкус). \
    Используй playwright-cli для музыки только как запасной вариант, если источника нет в Music Assistant, и в этом случае обязательно вызывай media_play_browser_audio(action=\"start\") для вывода звука на станцию. \
    Для автоматизации браузера используй playwright-cli через shell (CDP настроен в .playwright/cli.config.json). \
    Для долгих автономных задач используй engram-tasks-mcp (task_spawn), чтобы не блокировать диалог. \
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
             Используй playwright-cli для музыки только как запасной вариант, если источника нет в Music Assistant, и в этом случае обязательно вызывай media_play_browser_audio(action=\"start\") для вывода звука на станцию."
                .to_string()
        }
        MediaPlaybackMode::Browser => {
            let service = settings.browser_music_service;
            match service.service_url() {
                Some(url) => format!(
                    "Режим воспроизведения музыки — browser (напрямую в общем видимом браузере). \
                     Для музыки НЕ используй yt-dlp и провайдеры Music Assistant; открывай и запускай воспроизведение напрямую в общем видимом браузере через playwright-cli \
                     (начиная с выбранного сервиса {} по адресу {}, если пользователь явно не назвал другой сервис в запросе), \
                     и обязательно вызывай media_play_browser_audio(action=\"start\") для вывода звука на Станцию 2.",
                    browser_music_service_label(service),
                    url
                ),
                None => "Режим воспроизведения музыки — browser (напрямую в общем видимом браузере). \
                     Для музыки НЕ используй yt-dlp и провайдеры Music Assistant; выбирай подходящий музыкальный веб-сервис по контексту запроса, \
                     открывай и запускай воспроизведение напрямую в общем видимом браузере через playwright-cli \
                     и обязательно вызывай media_play_browser_audio(action=\"start\") для вывода звука на Станцию 2."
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

const VOICE_THREAD_COMPACT_TIMEOUT_SEC: u64 = 90;

#[derive(Debug, Clone, PartialEq, Eq)]
struct VoiceThreadSettings {
    playback: MediaPlaybackSettings,
    pipeline_mode: VoicePipelineMode,
    working_model: String,
    interactive_effort: String,
    reasoning_summary: String,
}

struct FsmInner {
    state: FsmState,
    idle_since: Instant,
    turn_seq: u64,
    session_id: Uuid,
    voice_thread_id: Option<String>,
    voice_thread_meta: Option<VoiceThreadRecord>,
    voice_thread_settings: Option<VoiceThreadSettings>,
    voice_thread_compacting: bool,
    voice_thread_compact_turn_pending: bool,
    voice_thread_compact_started_at: Option<Instant>,
    voice_thread_maintenance_task: Option<JoinHandle<()>>,
    active_turn_id: Option<String>,
    active_clip_id: Option<String>,
    active_approval_id: Option<String>,
    turn_completed: bool,
    audio_buffer: Vec<u8>,
    utterance_finalized: bool,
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
    phrase_tx: Option<mpsc::UnboundedSender<Option<String>>>,
    assistant_full_text: String,
    current_turn_user_text: Option<String>,
    current_turn_reasoning: Vec<String>,
    current_turn_tools: Vec<ToolCallSummary>,
    current_item_has_deltas: bool,
    tts_worker_task: Option<JoinHandle<()>>,
    announce_task: Option<JoinHandle<()>>,
    followup_task: Option<JoinHandle<()>>,
    process_audio_task: Option<JoinHandle<()>>,
    ducked: bool,
    bg_approval_request: Option<BgApprovalRequestCallback>,
    bg_approval_resolved: Option<BgApprovalResolvedCallback>,
    realtime_session: Option<Arc<RealtimeWsSession>>,
    realtime_event_task: Option<JoinHandle<()>>,
    realtime_idle_task: Option<JoinHandle<()>>,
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

pub struct DialogueFsm {
    config: DialogueConfig,
    dialogue_settings: Arc<std::sync::RwLock<DialogueRuntimeSettings>>,
    voice_config: Arc<Mutex<VoiceConfig>>,
    memory_config: Arc<Mutex<Option<MemoryConfig>>>,
    skills_dir: Arc<std::sync::RwLock<PathBuf>>,
    history_archiver: Arc<std::sync::RwLock<HistoryArchiver>>,
    phone_notifier: Arc<std::sync::RwLock<Option<Arc<dyn crate::notify::PhoneNotifier>>>>,
    admin_ui_url: Arc<std::sync::RwLock<Option<String>>>,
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
    state_mirror: Arc<std::sync::RwLock<(FsmState, Instant)>>,
    turn_seq_mirror: Arc<AtomicU64>,
    wake_lock: Mutex<()>,
    thread_init_lock: Mutex<()>,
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
            skills_dir: Arc::new(std::sync::RwLock::new(PathBuf::from("/var/lib/engram/skills"))),
            history_archiver: Arc::new(std::sync::RwLock::new(HistoryArchiver::noop())),
            phone_notifier: Arc::new(std::sync::RwLock::new(None)),
            admin_ui_url: Arc::new(std::sync::RwLock::new(None)),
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
                voice_thread_id: None,
                voice_thread_meta: None,
                voice_thread_settings: None,
                voice_thread_compacting: false,
                voice_thread_compact_turn_pending: false,
                voice_thread_compact_started_at: None,
                voice_thread_maintenance_task: None,
                active_turn_id: None,
                active_clip_id: None,
                active_approval_id: None,
                turn_completed: false,
                audio_buffer: Vec::new(),
                utterance_finalized: false,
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
                tts_worker_task: None,
                announce_task: None,
                followup_task: None,
                process_audio_task: None,
                ducked: false,
                bg_approval_request: None,
                bg_approval_resolved: None,
                realtime_session: None,
                realtime_event_task: None,
                realtime_idle_task: None,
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
            state_mirror: Arc::new(std::sync::RwLock::new((FsmState::Idle, now))),
            turn_seq_mirror: Arc::new(AtomicU64::new(0)),
            wake_lock: Mutex::new(()),
            thread_init_lock: Mutex::new(()),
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

    pub fn configure_skills_dir(&self, skills_dir: PathBuf) {
        *self.skills_dir.write().unwrap() = skills_dir;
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
        let event_task = g.realtime_event_task.take();
        let session = g.realtime_session.take();
        DetachedRealtimeHandles {
            session,
            event_task: if abort_event_task { event_task } else { None },
            idle_task: if abort_idle_task {
                g.realtime_idle_task.take()
            } else {
                None
            },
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
                this.schedule_voice_thread_maintenance().await;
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
        abort_join_handle_if_not_current(detached.idle_task);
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
        g.realtime_idle_task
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
            g.current_turn_delegation_ms = None;
            g.assistant_full_text.clear();
            g.first_audio_seen = false;
            self.transition_locked(&mut g, FsmState::Listening, None);
        }
        self.arm_realtime_watchdog(false).await;
    }

    pub fn state(&self) -> FsmState {
        self.state_mirror.read().unwrap().0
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
        self.state_mirror.read().unwrap().1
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

    fn cancel_voice_thread_maintenance_locked(g: &mut FsmInner) {
        abort_join_handle_if_not_current(g.voice_thread_maintenance_task.take());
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

    pub async fn reset_voice_thread(&self) {
        {
            let mut g = self.inner.lock().await;
            Self::cancel_voice_thread_maintenance_locked(&mut g);
            g.voice_thread_id = None;
            g.voice_thread_meta = None;
            g.voice_thread_settings = None;
            g.voice_thread_compacting = false;
            g.voice_thread_compact_turn_pending = false;
            g.voice_thread_compact_started_at = None;
        }
        if let Some(cfg) = self.memory_config.lock().await.as_ref() {
            if let Err(err) = clear_voice_thread_id(&cfg.voice_thread_file) {
                warn!("Failed to clear persisted voice thread ID: {err}");
            }
        }
    }

    async fn current_voice_thread_settings(&self) -> VoiceThreadSettings {
        let playback = self.state_store.media_playback_settings();
        let pipeline_mode = self.voice_config.lock().await.pipeline_mode;
        let cfg = self.opencode.config();
        VoiceThreadSettings {
            playback,
            pipeline_mode,
            working_model: cfg.working_model.trim().to_string(),
            interactive_effort: cfg.interactive_effort.trim().to_string(),
            reasoning_summary: cfg.reasoning_summary.trim().to_string(),
        }
    }

    pub async fn ensure_voice_thread(&self) -> anyhow::Result<String> {
        let current_settings = self.current_voice_thread_settings().await;
        let policy = self.voice_thread_policy();
        let now_sec = chrono::Utc::now().timestamp();
        {
            let mut g = self.inner.lock().await;
            Self::cancel_voice_thread_maintenance_locked(&mut g);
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
        let now_sec = chrono::Utc::now().timestamp();
        let had_in_memory_thread = {
            let mut g = self.inner.lock().await;
            Self::cancel_voice_thread_maintenance_locked(&mut g);
            Self::clear_stale_compacting_locked(&mut g);
            if let Some(tid) = g.voice_thread_id.clone() {
                let rotate_reason = g.voice_thread_meta.as_ref().and_then(|m| {
                    match evaluate_voice_thread_action(m, policy, now_sec) {
                        VoiceThreadAction::Rotate(reason) => Some(reason),
                        _ => None,
                    }
                });
                if g.voice_thread_settings.as_ref() == Some(&current_settings)
                    && !g.voice_thread_compacting
                    && rotate_reason.is_none()
                {
                    return Ok(tid);
                }
                if let Some(reason) = rotate_reason {
                    info!("Rotating in-memory OpenCode voice session {tid} ({reason})");
                } else if g.voice_thread_compacting {
                    info!("Rotating OpenCode voice session {tid} (voice wake arrived while compaction was in flight)");
                }
                g.voice_thread_id = None;
                g.voice_thread_meta = None;
                g.voice_thread_settings = None;
                g.voice_thread_compacting = false;
                g.voice_thread_compact_turn_pending = false;
                g.voice_thread_compact_started_at = None;
                true
            } else {
                false
            }
        };

        let memory_cfg = self.memory_config.lock().await.clone();
        let profile_opt = memory_cfg
            .as_ref()
            .and_then(|cfg| load_profile_instructions(&cfg.obsidian_vault_path));
        let skills_dir = self.skills_dir.read().unwrap().clone();
        let instructions = build_voice_instructions_for_mode(
            current_settings.playback,
            profile_opt.as_deref(),
            &skills_dir,
            current_settings.pipeline_mode,
        );

        if !had_in_memory_thread {
            if let Some(cfg) = memory_cfg.as_ref() {
                if let Some(mut saved_rec) = load_voice_thread_record(&cfg.voice_thread_file) {
                    if let VoiceThreadAction::Rotate(reason) =
                        evaluate_voice_thread_action(&saved_rec, policy, now_sec)
                    {
                        info!(
                            "Persisted OpenCode voice session {} requires rotation ({reason}); starting a fresh session",
                            saved_rec.thread_id
                        );
                        if let Err(err) = clear_voice_thread_id(&cfg.voice_thread_file) {
                            warn!("Failed to clear expired persisted voice thread ID: {err}");
                        }
                    } else {
                        let saved_id = saved_rec.thread_id.clone();
                        let resume_started = Instant::now();
                        match self
                            .opencode
                            .resume_session(&saved_id, &instructions)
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
            .create_session(&instructions, None, Some("voice_main"))
            .await?;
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
        Ok(tid)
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

    pub async fn schedule_voice_thread_maintenance(self: &Arc<Self>) {
        let policy = self.voice_thread_policy();
        let now_sec = chrono::Utc::now().timestamp();
        let should_schedule = {
            let mut g = self.inner.lock().await;
            Self::clear_stale_compacting_locked(&mut g);
            if !Self::can_run_voice_thread_maintenance_locked(&g, Instant::now()) {
                false
            } else {
                g.voice_thread_meta.as_ref().is_some_and(|meta| {
                    !matches!(
                        evaluate_voice_thread_action(meta, policy, now_sec),
                        VoiceThreadAction::None
                    )
                })
            }
        };
        if !should_schedule {
            return;
        }
        let delay_sec = self
            .opencode
            .config()
            .voice_thread_maintenance_idle_sec
            .clamp(0.0, 600.0);
        let this = Arc::clone(self);
        let handle = tokio::spawn(async move {
            if delay_sec > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(delay_sec)).await;
            }
            let _ = this.run_voice_thread_maintenance_now().await;
        });
        let prev = self
            .inner
            .lock()
            .await
            .voice_thread_maintenance_task
            .replace(handle);
        abort_join_handle_if_not_current(prev);
    }

    pub async fn run_voice_thread_maintenance_now(self: &Arc<Self>) -> VoiceThreadAction {
        if !self.opencode.is_connected() || !self.opencode.is_authenticated() {
            return VoiceThreadAction::None;
        }
        let policy = self.voice_thread_policy();
        let now_sec = chrono::Utc::now().timestamp();
        let (tid, action, detached_rt) = {
            let mut g = self.inner.lock().await;
            Self::clear_stale_compacting_locked(&mut g);
            if !Self::can_run_voice_thread_maintenance_locked(&g, Instant::now()) {
                return VoiceThreadAction::None;
            }
            let (Some(tid), Some(meta)) =
                (g.voice_thread_id.clone(), g.voice_thread_meta.as_ref())
            else {
                return VoiceThreadAction::None;
            };
            let action = evaluate_voice_thread_action(meta, policy, now_sec);
            if matches!(action, VoiceThreadAction::None) {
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
            (tid, action, detached)
        };

        if let Some(detached) = detached_rt {
            info!(
                thread_id = %tid,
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
                    && g.voice_thread_id.as_deref() == Some(tid.as_str());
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
                info!("Auto-rotating idle OpenCode voice session {tid} ({reason})");
                self.reset_voice_thread().await;
                self.spawn_warmup_voice_thread();
                action
            }
            VoiceThreadAction::Compact(reason) => {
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
                        self.reset_voice_thread().await;
                        self.spawn_warmup_voice_thread();
                        VoiceThreadAction::Rotate(reason)
                    }
                }
            }
        }
    }

    async fn record_voice_thread_compacted(&self, thread_id: &str) {
        let now_sec = chrono::Utc::now().timestamp();
        let is_mock = self.opencode.is_mock_mode();
        let rec_to_save = {
            let mut g = self.inner.lock().await;
            if g.voice_thread_id.as_deref() != Some(thread_id) {
                return;
            }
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
                info!(
                    thread_id = %thread_id,
                    compact_ms = ?compact_ms,
                    compaction_count = meta.compaction_count,
                    total_turns = meta.turn_count,
                    "OpenCode voice session compacted"
                );
                Some(meta.clone())
            } else {
                None
            }
        };
        if let Some(rec) = rec_to_save {
            self.persist_voice_thread_record(&rec).await;
            if self.state() == FsmState::Idle {
                if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade) {
                    this.spawn_warmup_voice_thread();
                }
            }
        }
    }

    async fn on_opencode_token_usage(&self, thread_id: &str, usage: ThreadTokenUsage) {
        if usage.last_input_tokens == 0 {
            return;
        }
        let now_sec = chrono::Utc::now().timestamp();
        let rec_to_save = {
            let mut g = self.inner.lock().await;
            if g.voice_thread_id.as_deref() != Some(thread_id) {
                return;
            }
            if g.voice_thread_compacting || g.voice_thread_compact_turn_pending {
                return;
            }
            let meta = g
                .voice_thread_meta
                .get_or_insert_with(|| VoiceThreadRecord::new(thread_id, now_sec));
            meta.last_input_tokens = usage.last_input_tokens;
            Some(meta.clone())
        };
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
        if new_state == FsmState::Idle {
            g.idle_since = Instant::now();
            g.active_turn_id = None;
        } else if let Some(tid) = turn_id {
            g.active_turn_id = Some(tid);
        }
        {
            let mut mirror = self.state_mirror.write().unwrap();
            mirror.0 = new_state;
            if new_state == FsmState::Idle {
                mirror.1 = g.idle_since;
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

    async fn send_station_stt_end(&self, text: &str) {
        if !self.is_web_live_active().await {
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
        abort_join_handle_if_not_current(g.realtime_idle_task.take());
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
        let mut g = self.inner.lock().await;
        g.policy = policy;
        if g.session_state.turn_count == 0 {
            g.session_state.last_window_sec = settings.follow_up_base_sec;
            g.followup_window_sec = settings.follow_up_base_sec;
        }
        self.sync_dialogue_metrics_locked(&g);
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
        let (need_rt_idle_teardown, is_web_live) = {
            let mut g = self.inner.lock().await;
            Self::cancel_followup_locked(&mut g);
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
            let was_local_fallback = g.realtime_local_fallback_active;
            g.realtime_turn_active = false;
            g.realtime_local_fallback_active = false;
            if was_local_fallback {
                Self::refresh_post_fallback_suppression_locked(&mut g, Instant::now());
            }
            g.phrase_tx = None;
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
            g.session_state.turn_count = 0;
            g.session_state.consecutive_rejected = 0;
            g.session_state.last_assistant_act = None;
            g.session_state.last_user_act = None;
            if let Some(r) = reason {
                g.session_state.last_close_reason = Some(r);
            }
            self.sync_dialogue_metrics_locked(&g);
            self.transition_locked(&mut g, FsmState::Idle, None);
            let need_rt = Self::has_active_realtime_locked(&g)
                && !g
                    .realtime_idle_task
                    .as_ref()
                    .is_some_and(|h| !h.is_finished());
            (need_rt, g.web_live_tx.is_some())
        };
        self.state_store.clear_active_turn();
        if !is_web_live {
            self.set_ducking(false).await;
            self.station.send_run_end().await;
            self.station.set_wake_sound(true).await;
        }
        if self.state() == FsmState::Idle {
            if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade) {
                if need_rt_idle_teardown {
                    this.schedule_realtime_idle_teardown().await;
                }
                this.schedule_voice_thread_maintenance().await;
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

        let (need_abort, recycle_stale_idle, prev_audio_task, new_session_id, is_awaiting_approval) = {
            let mut g = self.inner.lock().await;
            Self::cancel_followup_locked(&mut g);
            Self::cancel_realtime_idle_locked(&mut g);
            Self::cancel_voice_thread_maintenance_locked(&mut g);
            g.voice_thread_compact_turn_pending = false;
            self.bump_turn_seq_locked(&mut g);
            let sid = Uuid::new_v4();
            g.session_id = sid;
            let prev_audio = g.process_audio_task.take();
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
            (abort, recycle_stale, prev_audio, sid, g.state == FsmState::AwaitingApproval)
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
            g.audio_buffer.clear();
            g.utterance_finalized = false;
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
                        Self::has_active_realtime_locked(&g)
                            && !g
                                .realtime_idle_task
                                .as_ref()
                                .is_some_and(|h| !h.is_finished())
                    };
                    if interrupt_opencode {
                        self.state_store.clear_active_turn();
                    }
                    if need_rt_idle && self.state() == FsmState::Idle {
                        self.schedule_realtime_idle_teardown().await;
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
        let (owned, is_idle) = {
            let g = self.inner.lock().await;
            (g.web_live_session_id == Some(session_id), g.state == FsmState::Idle)
        };
        if !owned {
            return;
        }
        // If FSM returned to Idle while the user still has the live mic toggle ON,
        // automatically resume Listening on the first non-silent audio frame above room hum.
        if is_idle {
            if pcm16_frame_peak(pcm16_frame) < 300 {
                return;
            }
            let _ = self.handle_wake_or_start(false).await;
        }
        self.handle_audio_frame_inner(pcm16_frame).await;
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

    async fn handle_audio_frame_inner(self: &Arc<Self>, pcm16_frame: &[u8]) {
        let (rt_input_gain, rt_agc_max_gain, rt_noise_gate_peak) = {
            let vc = self.voice_config.lock().await;
            (
                vc.realtime_input_gain,
                vc.realtime_agc_max_gain,
                vc.realtime_noise_gate_peak,
            )
        };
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
            ResetApprovalVad(Uuid),
            Transcribe(Vec<u8>),
        }
        let action = {
            let mut g = self.inner.lock().await;
            if g.turn_seq != snap_seq || g.session_id != snap_session || g.utterance_finalized {
                return;
            }
            if decision.state == VadState::Speaking && g.state == FsmState::FollowUp {
                Self::cancel_followup_locked(&mut g);
            }
            if !decision.should_finalize {
                return;
            }
            g.utterance_finalized = true;

            if decision.state == VadState::NoSpeechTimeout {
                g.audio_buffer.clear();
                if g.state == FsmState::AwaitingApproval {
                    g.utterance_finalized = false;
                    let sid = Uuid::new_v4();
                    g.session_id = sid;
                    FrameAction::ResetApprovalVad(sid)
                } else {
                    FrameAction::ReturnIdle
                }
            } else {
                let raw = std::mem::take(&mut g.audio_buffer);
                if g.state != FsmState::AwaitingApproval {
                    g.came_from_followup = g.state == FsmState::FollowUp;
                    Self::cancel_followup_locked(&mut g);
                    g.response_started_at = Some(Instant::now());
                    self.transition_locked(&mut g, FsmState::Thinking, None);
                }
                FrameAction::Transcribe(raw)
            }
        };

        match action {
            FrameAction::ReturnIdle => {
                self.send_station_stt_end("").await;
                self.return_to_idle().await;
                self.after_return_to_idle_realtime().await;
            }
            FrameAction::ResetApprovalVad(sid) => {
                let _ = self.ml.vad_reset(&sid.to_string()).await;
            }
            FrameAction::Transcribe(raw_audio) => {
                self.send_station_stt_end("").await;
                self.spawn_process_recorded_audio(raw_audio, snap_seq).await;
            }
        }
    }

    pub async fn handle_stop(self: &Arc<Self>, abort: bool) {
        let (
            action,
            prev_audio_task,
            prev_tts_task,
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
                return;
            }
            if abort {
                let prev_task = g.process_audio_task.take();
                let prev_tts = g.tts_worker_task.take();
                if let Some(tx) = g.phrase_tx.take() {
                    let _ = tx.send(None);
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
                let hard_reset = g.state != FsmState::AwaitingApproval
                    && rt_involved
                    && (g.realtime_audio_frames > 0
                        || !g.realtime_pending_audio.is_empty()
                        || has_connect_task
                        || g.realtime_connecting
                        || was_delegation_in_flight);
                let interrupt_target = if (hard_reset && was_delegation_in_flight)
                    || (g.state == FsmState::Thinking && g.active_turn_id.is_some())
                {
                    g.voice_thread_id
                        .clone()
                        .map(|tid| (tid, g.active_turn_id.clone()))
                } else {
                    None
                };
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
                let clip_to_abort = g.active_clip_id.take();
                let ann_to_abort = g.announce_task.take();
                if g.state == FsmState::AwaitingApproval {
                    g.utterance_finalized = false;
                    (
                        StopAction::Noop,
                        prev_task,
                        prev_tts,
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
                        false,
                        None,
                        g.turn_seq,
                        None,
                    )
                } else if g.state == FsmState::AwaitingApproval {
                    g.utterance_finalized = false;
                    (
                        StopAction::Noop,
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
                        false,
                        None,
                        g.turn_seq,
                        None,
                    )
                }
            }
        };

        abort_join_handle_if_not_current(prev_audio_task);
        abort_join_handle_if_not_current(prev_tts_task);
        abort_join_handle_if_not_current(rt_ann_to_abort);
        if let Some(cid) = rt_clip_to_abort {
            self.publish_stream_abort(&cid).await;
        }

        match action {
            StopAction::Noop => {}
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
                let (still_current, reset_vad_sid) = {
                    let mut g = self.inner.lock().await;
                    if g.turn_seq != expected_seq {
                        (false, None)
                    } else if g.state == FsmState::AwaitingApproval {
                        g.utterance_finalized = false;
                        g.audio_buffer.clear();
                        let sid = Uuid::new_v4();
                        g.session_id = sid;
                        (false, Some(sid))
                    } else {
                        (true, None)
                    }
                };
                if let Some(sid) = reset_vad_sid {
                    let _ = self.ml.vad_reset(&sid.to_string()).await;
                }
                if still_current {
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
        let cleaned = text.trim();
        if cleaned.is_empty() {
            if self.handle_tier2_noise_rejection().await {
                return;
            }
            let (is_awaiting, reset_sid) = {
                let mut g = self.inner.lock().await;
                if g.state == FsmState::AwaitingApproval {
                    g.utterance_finalized = false;
                    g.audio_buffer.clear();
                    let sid = Uuid::new_v4();
                    g.session_id = sid;
                    (true, Some(sid))
                } else {
                    (false, None)
                }
            };
            if let Some(sid) = reset_sid {
                let _ = self.ml.vad_reset(&sid.to_string()).await;
            }
            if !is_awaiting {
                Self::clear_realtime_pending_audio_locked(&*self.inner.lock().await);
                self.return_to_idle_with_reason(Some(CloseReason::NoiseRejected))
                    .await;
                self.after_return_to_idle_realtime().await;
            }
            return;
        }

        // 1. Approval confirmation path (checked before Tier 2/3 so short "да"/"ок" resolves approvals)
        let approval_id = {
            let g = self.inner.lock().await;
            if g.state == FsmState::AwaitingApproval {
                g.active_approval_id.clone()
            } else {
                None
            }
        };
        if let Some(aid) = approval_id {
            self.state_store.add_transcript("user", cleaned, None);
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
                    let reset_sid = {
                        let mut g = self.inner.lock().await;
                        if g.state == FsmState::AwaitingApproval {
                            g.utterance_finalized = false;
                            g.audio_buffer.clear();
                            let sid = Uuid::new_v4();
                            g.session_id = sid;
                            Some(sid)
                        } else {
                            None
                        }
                    };
                    if let Some(sid) = reset_sid {
                        let _ = self.ml.vad_reset(&sid.to_string()).await;
                    }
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

        self.state_store.add_transcript("user", cleaned, None);

        // Tier 3: Fast-Path Closing Intent Engine before OpenCode
        if classification.is_closing {
            let close_reason = if classification.act == UserDialogueAct::ClosingExplicit {
                CloseReason::ExplicitClosing
            } else {
                CloseReason::SoftClosing
            };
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
            let ack_target = self.inner.lock().await.turn_audio_target;
            let _ = self.speak_one_shot_for_target(ack, false, ack_target).await;
            self.return_to_idle_with_reason(Some(close_reason)).await;
            self.after_return_to_idle_realtime().await;
            return;
        }

        // 2. Local media command interception BEFORE calling OpenCode
        if let Some(local_cmd) = match_local_command(cleaned) {
            info!(
                "Intercepted local media command: {} ({:?})",
                local_cmd.action, local_cmd.value
            );
            if let Some(cb) = &self.on_local_media_command {
                let _ = cb(local_cmd.clone()).await;
            }
            if let Some(earcon_cb) = &self.on_earcon {
                earcon_cb(local_cmd.earcon.clone()).await;
            }
            self.state_store.add_transcript(
                "system",
                format!("Локальная команда медиа: {}", local_cmd.action),
                None,
            );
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

        self.state_store.add_transcript("user", cleaned, None);

        // Support quick local media commands typed in chat too (e.g. "пауза", "тише")
        if let Some(local_cmd) = match_local_command(cleaned) {
            info!(
                "Intercepted local media command from text chat: {} ({:?})",
                local_cmd.action, local_cmd.value
            );
            if let Some(cb) = &self.on_local_media_command {
                let _ = cb(local_cmd.clone()).await;
            }
            self.state_store.add_transcript(
                "system",
                format!("Локальная команда медиа: {}", local_cmd.action),
                None,
            );
            return Ok(());
        }

        {
            let mut g = self.inner.lock().await;
            let target = if speak {
                Self::current_web_live_target_locked(&g).unwrap_or(ResponseAudioTarget::Station)
            } else {
                ResponseAudioTarget::None
            };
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
            self.handle_text_message(cleaned, false).await?;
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

        if let Err(err) = self.handle_text_message(cleaned, false).await {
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
        let (norm_tts, chunker_cfg) = {
            let vc = self.voice_config.lock().await;
            (vc.tts_normalization.normalizes_tts(), vc.tts_chunker)
        };
        let (epoch, phrase_rx) = {
            let mut g = self.inner.lock().await;
            Self::cancel_voice_thread_maintenance_locked(&mut g);
            let epoch = self.bump_turn_seq_locked(&mut g);
            g.turn_completed = false;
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

        if let Some(phrase_rx) = phrase_rx {
            let this = Arc::clone(self);
            let handle = tokio::spawn(async move {
                this.run_tts_pipeline(phrase_rx, epoch).await;
            });
            self.inner.lock().await.tts_worker_task = Some(handle);
        }

        match self
            .opencode
            .send_prompt(&thread_id, user_text, PromptOptions::default())
            .await
        {
            Ok(turn_id) => {
                let stale = {
                    let mut g = self.inner.lock().await;
                    if g.turn_seq != epoch {
                        true
                    } else {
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

    async fn handle_opencode_turn_error(self: &Arc<Self>, epoch: u64, err_msg: &str) {
        let (is_current, was_silent_turn, turn_target, web_waiter) = {
            let mut g = self.inner.lock().await;
            let is_cur = g.turn_seq == epoch;
            let silent = !g.current_turn_speak;
            let target = g.turn_audio_target;
            let waiter = if is_cur { g.web_reply_waiter.take() } else { None };
            (is_cur, silent, target, waiter)
        };
        if !is_current {
            info!("Ignoring error from stale turn epoch {epoch}: {err_msg}");
            return;
        }
        warn!("Failed to start OpenCode turn: {err_msg}");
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
        let should_init = self
            .state_store
            .active_turn_snapshot()
            .is_none_or(|cur| cur.turn_id != tid);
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
            let g = self.inner.lock().await;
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
                if let (Some(incoming), Some(active)) = (turn_id, g.active_turn_id.as_deref()) {
                    if incoming != active {
                        return;
                    }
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
            let g = self.inner.lock().await;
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
                if let (Some(incoming), Some(active)) = (turn_id, g.active_turn_id.as_deref()) {
                    if incoming != active {
                        return;
                    }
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
        if let (Some(incoming), Some(active)) = (turn_id, g.active_turn_id.as_deref()) {
            if incoming != active {
                return;
            }
        }

        if !g.first_token_seen {
            g.first_token_seen = true;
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
        let phrases = g.chunker.feed(&clean_delta);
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
        if let (Some(incoming), Some(active)) = (turn_id, g.active_turn_id.as_deref()) {
            if incoming != active {
                return;
            }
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
        if let (Some(incoming), Some(active)) = (turn_id, g.active_turn_id.as_deref()) {
            if incoming != active {
                return;
            }
        }

        if !g.current_item_has_deltas {
            if let Some(full_item) = text {
                if !full_item.is_empty() {
                    if !g.first_token_seen {
                        g.first_token_seen = true;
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
                        let phrases = g.chunker.feed(&clean_item);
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
                let phrases = g.chunker.feed(&rem);
                if let Some(tx) = &g.phrase_tx {
                    for p in phrases {
                        let _ = tx.send(Some(p));
                    }
                }
            }
        }

        let flushed = g.chunker.flush();
        if let Some(tx) = &g.phrase_tx {
            for p in flushed {
                let _ = tx.send(Some(p));
            }
        }
        g.current_item_has_deltas = false;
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
                if let (Some(incoming), Some(active)) = (turn_id, g.active_turn_id.as_deref()) {
                    if incoming != active {
                        return;
                    }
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
                if let (Some(incoming), Some(active)) = (turn_id, g.active_turn_id.as_deref()) {
                    if incoming != active {
                        return;
                    }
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

    async fn on_opencode_turn_completed(&self, thread_id: &str, turn_id: Option<&str>, _params: &Value) {
        let now_sec = chrono::Utc::now().timestamp();
        let norm_mode = self.tts_normalization_mode().await;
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
                let meta = g
                    .voice_thread_meta
                    .get_or_insert_with(|| VoiceThreadRecord::new(thread_id, now_sec));
                meta.turn_count = meta.turn_count.saturating_add(1);
                meta.turns_since_compact = meta.turns_since_compact.saturating_add(1);
                let rec = meta.clone();
                drop(g);
                if let Some(dms) = delegation_ms {
                    info!(
                        thread_id = %thread_id,
                        delegation_ms = (dms * 10.0).round() / 10.0,
                        "Realtime WS delegation turn completed"
                    );
                    self.state_store.record_delegation_latency(dms);
                }
                self.persist_voice_thread_record(&rec).await;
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
                    this.schedule_voice_thread_maintenance().await;
                }
                return;
            }
            if let (Some(incoming), Some(active)) = (turn_id, g.active_turn_id.as_deref()) {
                if incoming != active {
                    return;
                }
            }
            g.turn_completed = true;
            g.active_turn_id = None;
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
                let extra = g.chunker.feed(&rem);
                if let Some(tx) = &g.phrase_tx {
                    for p in extra {
                        let _ = tx.send(Some(p));
                    }
                }
            }
            let tails = g.chunker.flush();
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
                Some((full, total_ms, user_text, reasoning, tools, choices))
            };
            (info_opt, Some(rec), g.state == FsmState::Idle)
        };

        if let Some(rec) = rec_to_save {
            self.persist_voice_thread_record(&rec).await;
        }
        if schedule_maintenance {
            if let Some(this) = self.self_ref.get().and_then(std::sync::Weak::upgrade) {
                this.schedule_voice_thread_maintenance().await;
                this.after_return_to_idle_realtime().await;
            }
        }

        let active_turn_opt = self.state_store.active_turn_snapshot();
        self.state_store.clear_active_turn();

        if let Some((full_text, total_ms, user_text, reasoning, tools, choices)) = transcript_info {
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
            self.state_store.add_assistant_transcript_with_choices(
                &full_text,
                total_ms,
                resolved_turn_id,
                reasoning_summary,
                thinking,
                choices,
            );
            let archiver = self.history_archiver.read().unwrap().clone();
            archiver.record_turn(HistoryTurnEntry::now(
                user_text,
                reasoning,
                tools,
                full_text,
            ));
        }
    }

    // --- Streaming TTS pipeline ---

    async fn apply_local_tts_output_gain(&self, tts_audio: &mut crate::ml_client::TtsAudio) {
        let output_gain = self.realtime_output_gain().await;
        normalize_local_tts_pcm16_in_place(&mut tts_audio.pcm16, output_gain);
    }

    async fn synthesize_with_metrics(&self, phrase: &str) -> anyhow::Result<crate::ml_client::TtsAudio> {
        let mut tts_audio = self.ml.tts_synthesize(phrase).await?;
        self.apply_local_tts_output_gain(&mut tts_audio).await;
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

    async fn run_tts_pipeline(
        self: Arc<Self>,
        mut phrase_rx: mpsc::UnboundedReceiver<Option<String>>,
        epoch: u64,
    ) {
        let mut current_clip_id: Option<String> = None;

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
            while let Some(item) = phrase_rx.recv().await {
                let Some(phrase) = item else {
                    break;
                };
                if self.inner.lock().await.turn_seq != epoch {
                    break;
                }
                if audio_suppressed {
                    continue;
                }
                let tts_audio = match self.synthesize_with_metrics(&phrase).await {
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
                if clip_id_opt.is_none() {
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
                        g.policy
                            .decide_pre_announce(
                                g.current_user_act,
                                g.current_llm_directive,
                                &g.assistant_full_text,
                                &g.session_state,
                                g.current_is_local_command,
                            )
                            .should_continue
                    };
                    let this = Arc::clone(&self);
                    let p_clone = phrase.clone();
                    let handle = tokio::spawn(async move {
                        this.dispatch_announce(&url, &p_clone, expect_follow_up, epoch, web_done_rx)
                            .await;
                    });
                    self.inner.lock().await.announce_task = Some(handle);
                }
                if let Some(cid) = clip_id_opt.as_deref() {
                    self.publish_stream_chunk(cid, tts_audio.pcm16).await;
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
            let Some(Some(mut current_phrase)) = phrase_rx.recv().await else {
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
                let tts_audio = match self.synthesize_with_metrics(&current_phrase).await {
                    Ok(a) => a,
                    Err(err) => {
                        warn!("TTS synthesis failed in sequential pipeline: {err}");
                        self.recover_pipeline_error(current_clip_id.as_deref(), epoch)
                            .await;
                        return;
                    }
                };
                let next_phrase = phrase_rx.recv().await.flatten();
                let is_last = next_phrase.is_none();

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
                        && g.policy
                            .decide_pre_announce(
                                g.current_user_act,
                                g.current_llm_directive,
                                &g.assistant_full_text,
                                &g.session_state,
                                g.current_is_local_command,
                            )
                            .should_continue
                };
                if expect_follow_up {
                    self.station.set_wake_sound(false).await;
                }
                let _ = self
                    .station
                    .announce(&url, &current_phrase, expect_follow_up, Duration::from_secs(60))
                    .await;
                if is_last {
                    self.handle_announcement_finished(expect_follow_up, Some(epoch))
                        .await;
                    break;
                }
                if let Some(np) = next_phrase {
                    current_phrase = np;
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
        let (clip_id, tts_task, ann_task, audio_task, thread_id, turn_id) = {
            let mut g = self.inner.lock().await;
            self.bump_turn_seq_locked(&mut g);
            let clip_id = g.active_clip_id.take();
            let tts_task = g.tts_worker_task.take();
            let ann_task = g.announce_task.take();
            let audio_task = if abort_audio_task {
                g.process_audio_task.take()
            } else {
                None
            };
            let thread_id = g.voice_thread_id.clone();
            let turn_id = g.active_turn_id.take();
            if let Some(tx) = g.phrase_tx.take() {
                let _ = tx.send(None);
            }
            if let Some(waiter) = g.web_reply_waiter.take() {
                let _ = waiter.send(Err("interrupted".to_string()));
            }
            if let Some(done_tx) = g.web_playback_done_tx.take() {
                let _ = done_tx.send(false);
            }
            (clip_id, tts_task, ann_task, audio_task, thread_id, turn_id)
        };

        if let Some(cid) = clip_id {
            self.publish_stream_abort(&cid).await;
        }
        self.state_store.clear_active_turn();
        abort_and_await_if_not_current(audio_task).await;
        abort_and_await_if_not_current(tts_task).await;
        abort_and_await_if_not_current(ann_task).await;
        if interrupt_opencode && self.opencode.is_connected() {
            if let (Some(tid), Some(_turn_id)) = (thread_id, turn_id) {
                if let Err(err) = self.opencode.interrupt_session(&tid).await {
                    warn!("Failed to interrupt OpenCode session during barge-in: {err}");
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
                let entered = g.state == FsmState::Idle;
                let ep = if entered {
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
        if entered_speaking && is_station {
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
                }
                return false;
            }
        };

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

        answers
    }

    pub async fn handle_approval_request(&self, req: OpenCodeApprovalRequest) -> ApprovalDecision {
        let timeout_sec = self.config.approval_timeout_sec;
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
        let (old_session, old_event_task, old_idle_task) = {
            let mut g = self.inner.lock().await;
            g.realtime_session_gen = g.realtime_session_gen.wrapping_add(1);
            g.realtime_connected = false;
            (
                g.realtime_session.take(),
                g.realtime_event_task.take(),
                g.realtime_idle_task.take(),
            )
        };
        abort_join_handle_if_not_current(old_idle_task);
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
        let prompt = build_realtime_voice_prompt(&voice_cfg.realtime_prompt, settings);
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
                let (fallback_seq, session_id_for_vad, has_enough_audio, should_fallback, should_idle) = {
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
                        (g.turn_seq, Some(g.session_id), enough, true, false)
                    } else if active {
                        g.realtime_turn_active = false;
                        g.utterance_finalized = true;
                        g.audio_buffer.clear();
                        (g.turn_seq, None, false, false, true)
                    } else {
                        (g.turn_seq, None, false, false, false)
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
                        self.state_store.add_transcript(
                            "user",
                            format!("Локальная команда медиа: {trimmed}"),
                            None,
                        );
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
                            (true, false, None, None)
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
                                    (false, false, None, Some((true, 0u64, None, None, None, None)))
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
                                        false,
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
                                    false,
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
                                let was_recorded = g.realtime_user_recorded;
                                g.realtime_user_recorded = true;
                                (
                                    false,
                                    !was_recorded,
                                    Some(format!("rt-turn-{}", g.turn_seq)),
                                    None,
                                )
                            }
                        } else {
                            (false, false, None, None)
                        }
                    };
                    if stale_session2 {
                        break;
                    }
                    if let Some((stay_followup, close_epoch, close_reason, ack_phrase, cid, ann)) =
                        rt_tier_action
                    {
                        if !stay_followup {
                            abort_and_await_if_not_current(ann).await;
                            if let Some(cid) = cid {
                                self.publish_stream_abort(&cid).await;
                            }
                            if let Some(ack) = ack_phrase {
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
                    if should_record {
                        self.state_store.add_transcript("user", &trimmed, None);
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
                            user_text_to_record: Option<String>,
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
                                    Some(g.realtime_user_transcript.trim().to_string())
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
                                if let Some(ut) = &user_text_to_record {
                                    self.state_store.add_transcript("user", ut, None);
                                }
                                self.send_station_stt_end(
                                    user_text_to_record.as_deref().unwrap_or(""),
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
                                (false, Some(format!("rt-turn-{}", g.turn_seq)))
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
                                g.completed_realtime_turn = Some(CompletedTurnContext {
                                    user_transcript: rt_user.clone(),
                                    assistant_transcript: txt.clone(),
                                    turn_epoch: g.turn_seq,
                                });
                                let rt_reasoning = std::mem::take(&mut g.current_turn_reasoning);
                                let rt_tools = std::mem::take(&mut g.current_turn_tools);
                                let total_ms = g
                                    .realtime_last_speech_at
                                    .or(g.utterance_started_at)
                                    .or(g.response_started_at)
                                    .map(|t| t.elapsed().as_secs_f64() * 1000.0);
                                let rt_turn_id = format!("rt-turn-{}", g.turn_seq);
                                let fallback_local_cmd = if !g.realtime_local_cmd_handled
                                    && rt_tools.is_empty()
                                    && !g.realtime_delegation_in_flight
                                    && !g.realtime_turn_delegated
                                    && !rt_user.is_empty()
                                {
                                    if let Some(cmd) = match_local_command(&rt_user) {
                                        g.realtime_local_cmd_handled = true;
                                        Some(cmd)
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                };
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
                                        rt_user,
                                        rt_reasoning,
                                        rt_tools,
                                        total_ms,
                                        rt_turn_id,
                                        fallback_local_cmd,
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
                        rt_reasoning,
                        rt_tools,
                        total_ms,
                        rt_turn_id,
                        fallback_local_cmd,
                    )) = finalize
                    else {
                        continue;
                    };
                    let active_turn_opt = self.state_store.active_turn_snapshot();
                    self.state_store.clear_active_turn();
                    if let Some(cmd) = fallback_local_cmd {
                        if let Some(cb) = &self.on_local_media_command {
                            let _ = cb(cmd).await;
                        }
                    }
                    if !transcript_to_log.is_empty() {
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
                        let resolved_turn_id = active_turn_opt
                            .map(|t| t.turn_id)
                            .or(Some(rt_turn_id));
                        self.state_store.add_assistant_transcript(
                            &transcript_to_log,
                            total_ms,
                            resolved_turn_id,
                            reasoning_summary,
                            thinking,
                        );
                        let archiver = self.history_archiver.read().unwrap().clone();
                        archiver.record_turn(HistoryTurnEntry::now(
                            rt_user,
                            rt_reasoning,
                            rt_tools,
                            &transcript_to_log,
                        ));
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
        let timeout_sec = self
            .voice_config
            .lock()
            .await
            .realtime_idle_timeout_sec
            .clamp(0.01, 1800.0);
        let this = Arc::clone(self);
        let handle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs_f64(timeout_sec)).await;
                let mut g = this.inner.lock().await;
                if g.state != FsmState::Idle || !Self::has_active_realtime_locked(&g) {
                    return;
                }
                if g.realtime_delegation_in_flight {
                    let expired = g
                        .realtime_delegation_started_at
                        .is_some_and(|t| t.elapsed() >= Duration::from_secs(180));
                    if !expired {
                        tracing::debug!(
                            "Realtime WS idle timeout ({timeout_sec}s) deferred: delegation in flight."
                        );
                        continue;
                    }
                    g.realtime_delegation_in_flight = false;
                    g.realtime_active_delegation_ids.clear();
                    g.realtime_delegation_started_at = None;
                }
                if g.realtime_proactive_allowed_until
                    .is_some_and(|until| Instant::now() < until)
                {
                    tracing::debug!(
                        "Realtime WS idle timeout ({timeout_sec}s) deferred: post-delegation proactive window active."
                    );
                    continue;
                }
                drop(g);
                info!("Realtime WS idle timeout ({timeout_sec}s); closing session.");
                this.shutdown_realtime_inner(None, true, false, true).await;
                return;
            }
        });
        let prev = self.inner.lock().await.realtime_idle_task.replace(handle);
        abort_join_handle_if_not_current(prev);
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
    idle_task: Option<JoinHandle<()>>,
    connect_task: Option<JoinHandle<()>>,
    reconnect_task: Option<JoinHandle<()>>,
    watchdog_task: Option<JoinHandle<()>>,
}

enum StopAction {
    Noop,
    Idle,
    Transcribe(Vec<u8>, u64),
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

        // Default 3.5 -> active-speech RMS normalized to ~-18 dBFS (~5800 peak for sine)
        fsm.set_realtime_output_gain(3.5).await;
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

        // Minimum 0.5 -> ~0.143x attenuation relative to normalized unity
        fsm.set_realtime_output_gain(0.5).await;
        let web_quiet = fsm.synthesize_web_tts("Тест").await.unwrap();
        let stream_quiet = fsm.synthesize_with_metrics("Тест").await.unwrap();
        assert!(peak_of(&web_quiet.pcm16) > 0 && peak_of(&web_quiet.pcm16) < peak_of(&web_unity.pcm16) / 4);
        assert_eq!(peak_of(&web_quiet.pcm16), peak_of(&stream_quiet.pcm16));

        // Maximum 10.0 -> ~2.857x boost above normalized unity with soft tanh ceiling (< full-scale)
        fsm.set_realtime_output_gain(10.0).await;
        let web_loud = fsm.synthesize_web_tts("Тест").await.unwrap();
        let stream_loud = fsm.synthesize_with_metrics("Тест").await.unwrap();
        assert!(peak_of(&web_loud.pcm16) > peak_of(&web_unity.pcm16) * 2);
        assert!(peak_of(&web_loud.pcm16) < 32_767);
        assert_eq!(peak_of(&web_loud.pcm16), peak_of(&stream_loud.pcm16));
    }
}
