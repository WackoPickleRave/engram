use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, oneshot};
use uuid::Uuid;

use crate::config::{BrowserMusicService, MediaPlaybackMode, MediaPlaybackSettings};

pub fn iso_utc(dt: Option<DateTime<Utc>>) -> String {
    let ts = dt.unwrap_or_else(Utc::now);
    ts.to_rfc3339_opts(SecondsFormat::Secs, false)
}

pub fn new_message_id() -> String {
    format!("msg_{}", Uuid::new_v4().simple())
}

pub fn unix_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Truncates `s` to at most `max_bytes` bytes at a valid UTF-8 character boundary.
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    s[..idx].to_string()
}

/// Returns the trailing slice of `s` of at most `max_bytes` bytes at a valid UTF-8 character boundary.
pub fn tail_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut idx = s.len().saturating_sub(max_bytes);
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    s[idx..].to_string()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedPanelState {
    pub synced: bool,
    pub source: String, // live | mock | offline | demo
    pub on: bool,
    pub brightness: f32,
    pub color_brightness: f32,
    pub rgb: [f32; 3],
    pub effect: String,
    pub available_effects: Vec<String>,
    pub led_speed: f32,
    pub led_speed_min: f32,
    pub led_speed_max: f32,
    pub led_speed_step: f32,
    pub music_visualization: String,
    pub available_music_visualizations: Vec<String>,
    pub voice_indication: bool,
    pub illuminance_lx: Option<f32>,
    pub voice_state: String,
    pub mic_muted: bool,
    pub volume: Option<f32>,
    pub media_playing: bool,
    #[serde(default)]
    pub engine_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_error: Option<String>,
    pub seq: u64,
    pub updated_at: String,
}

impl Default for LedPanelState {
    fn default() -> Self {
        Self {
            synced: false,
            source: "offline".to_string(),
            on: true,
            brightness: 0.75,
            color_brightness: 1.0,
            rgb: [1.0, 1.0, 1.0],
            effect: "None".to_string(),
            available_effects: vec![
                "None".into(),
                "Radar".into(),
                "Ripple".into(),
                "Rain".into(),
                "Matrix".into(),
                "Plasma".into(),
                "Waves".into(),
                "Spiral".into(),
                "Heartbeat".into(),
            ],
            led_speed: 1.0,
            led_speed_min: 0.25,
            led_speed_max: 4.0,
            led_speed_step: 0.05,
            music_visualization: "All styles".to_string(),
            available_music_visualizations: vec![
                "Off".into(),
                "All styles".into(),
                "Spectrum".into(),
                "Pulse".into(),
                "Disco".into(),
                "Polar".into(),
            ],
            voice_indication: true,
            illuminance_lx: None,
            voice_state: "idle".to_string(),
            mic_muted: false,
            volume: None,
            media_playing: false,
            engine_available: false,
            engine_error: None,
            seq: 1,
            updated_at: iso_utc(None),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StationState {
    pub connected: bool,
    pub mode: String, // live | mock | unconfigured
    pub heartbeat_at: Option<String>,
    pub native_api_status: String,
    pub last_error: Option<String>,
    pub vqe_status: String,
    pub spotter_status: String,
    pub announce_status: String,
    pub sendspin_status: String,
    pub mic_muted: bool,
    pub led_state: String,
    pub last_button_event: Option<String>,
    pub entity_count: usize,
    pub voice_feature_flags: u32,
    pub led_panel: LedPanelState,
}

impl Default for StationState {
    fn default() -> Self {
        Self {
            connected: false,
            mode: "unconfigured".to_string(),
            heartbeat_at: None,
            native_api_status: "disconnected".to_string(),
            last_error: None,
            vqe_status: "unknown".to_string(),
            spotter_status: "unknown".to_string(),
            announce_status: "idle".to_string(),
            sendspin_status: "unknown".to_string(),
            mic_muted: false,
            led_state: "idle".to_string(),
            last_button_event: None,
            entity_count: 0,
            voice_feature_flags: 0,
            led_panel: LedPanelState::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LatencyMetrics {
    pub stt_ms: Option<f64>,
    pub llm_first_token_ms: Option<f64>,
    pub tts_first_audio_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tts_chunk_ms: Option<f64>,
    pub total_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation_ms: Option<f64>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingStepKind {
    Reasoning,
    Tool,
    Command,
    Approval,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingStepStatus {
    Running,
    Completed,
    Failed,
}

use crate::memory::{
    redact_secrets, redact_secrets_json, truncate_head_tail_utf8, truncate_utf8_cap,
};

pub const STEP_COMMAND_MAX_BYTES: usize = 2048;
pub const STEP_ARGS_MAX_BYTES: usize = 2048;
pub const STEP_RESULT_HEAD_BYTES: usize = 1536;
pub const STEP_RESULT_TAIL_BYTES: usize = 1536;
pub const STEP_ERROR_MAX_BYTES: usize = 1024;
pub const STEP_DETAIL_MAX_BYTES: usize = 256;
pub const MAX_TASK_STEPS: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ThinkingStep {
    pub id: String,
    pub kind: ThinkingStepKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_json: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub status: ThinkingStepStatus,
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

impl ThinkingStep {
    /// Redact secrets and cap field sizes so persisted `steps_json` and SSE payloads stay bounded.
    pub fn sanitize_bounds(&mut self) {
        self.detail = self
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_utf8_cap(&redact_secrets(s), STEP_DETAIL_MAX_BYTES));
        self.command = self
            .command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_utf8_cap(&redact_secrets(s), STEP_COMMAND_MAX_BYTES));
        if self.kind == ThinkingStepKind::Command && self.command.is_some() {
            self.args_json = None;
        } else {
            self.args_json = self
                .args_json
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| truncate_utf8_cap(&redact_secrets_json(s), STEP_ARGS_MAX_BYTES));
        }
        self.result_preview = self
            .result_preview
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                truncate_head_tail_utf8(
                    &redact_secrets(s),
                    STEP_RESULT_HEAD_BYTES,
                    STEP_RESULT_TAIL_BYTES,
                )
            });
        self.error = self
            .error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_utf8_cap(&redact_secrets(s), STEP_ERROR_MAX_BYTES));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveTurnSnapshot {
    pub turn_id: String,
    pub phase: String, // "thinking" | "calling_tool" | "waiting_approval" | "responding"
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reasoning_text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<ThinkingStep>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub partial_reply: String,
}

impl ActiveTurnSnapshot {
    pub fn enforce_caps(&mut self) {
        if self.reasoning_text.len() > 4096 {
            self.reasoning_text = tail_utf8_bytes(&self.reasoning_text, 4096);
        }
        if self.partial_reply.len() > 8192 {
            self.partial_reply = tail_utf8_bytes(&self.partial_reply, 8192);
        }
        if self.steps.len() > 24 {
            let drain_count = self.steps.len() - 24;
            self.steps.drain(0..drain_count);
        }
    }
}

pub fn complete_thinking_step(
    steps: &mut Vec<ThinkingStep>,
    name: &str,
    summary: &str,
    is_failed: bool,
) {
    let now = unix_ms_now();
    let next_status = if is_failed {
        ThinkingStepStatus::Failed
    } else {
        ThinkingStepStatus::Completed
    };
    let idx = steps
        .iter()
        .rposition(|s| {
            matches!(s.kind, ThinkingStepKind::Tool | ThinkingStepKind::Command)
                && s.status == ThinkingStepStatus::Running
                && s.label == name
        })
        .or_else(|| {
            steps.iter().rposition(|s| {
                matches!(s.kind, ThinkingStepKind::Tool | ThinkingStepKind::Command)
                    && s.status == ThinkingStepStatus::Running
            })
        });
    let trimmed = summary.trim();
    let is_bare_status = trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("completed")
        || trimmed.eq_ignore_ascii_case("failed")
        || trimmed.eq_ignore_ascii_case("error");
    if let Some(i) = idx {
        let step = &mut steps[i];
        step.status = next_status;
        step.finished_at = Some(now);
        step.duration_ms = Some(now.saturating_sub(step.started_at));
        if !is_bare_status && (step.detail.is_none() || is_failed) {
            step.detail = Some(trimmed.to_string());
        }
    } else {
        steps.push(ThinkingStep {
            id: format!("tool-{}", steps.len() + 1),
            kind: if name == "shell" {
                ThinkingStepKind::Command
            } else {
                ThinkingStepKind::Tool
            },
            label: name.to_string(),
            detail: (!is_bare_status).then(|| trimmed.to_string()),
            args_json: None,
            result_preview: None,
            command: None,
            exit_code: None,
            error: None,
            status: next_status,
            started_at: now,
            finished_at: Some(now),
            duration_ms: Some(0),
        });
    }
}

pub const THREAD_DIVIDER_LABEL: &str = "Новый тред";
// shortcut: fixed 150-entry live transcript ring buffer (120 SQLite messages + dividers); upgrade to cross-thread cursor pagination if users need deeper live scrollback
pub const MAX_TRANSCRIPT_ENTRIES: usize = 150;

pub fn thread_divider_id(thread_id: &str) -> String {
    format!("divider-{thread_id}")
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptKind {
    #[default]
    Message,
    TaskEvent,
    T3Watch,
    SystemNotice,
    ThreadDivider,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskEventRef {
    pub task_id: String,
    pub source: String, // "opencode_task" | "t3_watch"
    pub title: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChoiceOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TranscriptChoices {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    pub options: Vec<ChoiceOption>,
    #[serde(default = "default_allow_custom")]
    pub allow_custom: bool,
}

fn default_allow_custom() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserInputQuestion {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    pub question: String,
    #[serde(default)]
    pub options: Vec<ChoiceOption>,
    #[serde(default = "default_allow_custom")]
    pub allow_custom: bool,
    #[serde(default)]
    pub is_secret: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserInputRequestRecord {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub questions: Vec<UserInputQuestion>,
    pub status: String, // pending | answered | expired | cancelled
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub answers: HashMap<String, Vec<String>>,
    pub created_at: String,
    pub expires_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub id: String,
    pub role: String, // user | assistant | system
    pub text: String,
    pub timestamp: String,
    pub latency_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub kind: TranscriptKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thinking: Vec<ThinkingStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_ref: Option<TaskEventRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choices: Option<TranscriptChoices>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRecord {
    pub approval_id: String,
    pub action: String,
    pub initiator: String,
    pub status: String, // pending | approved | denied | expired
    pub created_at: String,
    pub expires_at: String,
    pub resolved_at: Option<String>,
    pub resolved_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaSubsystemState {
    pub music_assistant_connected: bool,
    pub music_assistant_status: String,
    pub source: String,
    pub playback_state: String,
    pub track_title: String,
    pub artist: String,
    pub volume: Option<i32>,
    pub ducking_active: bool,
    pub browser_bridge_connected: bool,
    pub browser_bridge_status: String,
    pub browser_active_url: String,
    pub browser_streaming: bool,
    #[serde(default)]
    pub browser_audio_active: Option<bool>,
    pub playback_mode: String,
    pub browser_music_service: String,
    pub browser_music_service_url: Option<String>,
}

impl Default for MediaSubsystemState {
    fn default() -> Self {
        let mode = MediaPlaybackMode::default();
        let service = BrowserMusicService::default();
        Self {
            music_assistant_connected: false,
            music_assistant_status: "disconnected".to_string(),
            source: "none".to_string(),
            playback_state: "idle".to_string(),
            track_title: String::new(),
            artist: String::new(),
            volume: None,
            ducking_active: false,
            browser_bridge_connected: false,
            browser_bridge_status: "disconnected".to_string(),
            browser_active_url: String::new(),
            browser_streaming: false,
            browser_audio_active: None,
            playback_mode: mode.as_str().to_string(),
            browser_music_service: service.as_str().to_string(),
            browser_music_service_url: service.service_url().map(str::to_string),
        }
    }
}

pub const TASK_KIND_BACKGROUND: &str = "background";
pub const TASK_KIND_ASSISTANT_WORK: &str = "assistant_work";

fn default_task_kind() -> String {
    TASK_KIND_BACKGROUND.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundTaskRecord {
    pub task_id: String,
    pub title: String,
    pub status: String, // running | waiting_approval | completed | failed | cancelled
    #[serde(default = "default_task_kind")]
    pub kind: String, // "background" | "assistant_work"
    pub summary: String,
    pub progress: String,
    pub created_at: String,
    pub updated_at: String,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<ThinkingStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_sec: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct T3WatchRecord {
    pub watch_id: String,
    pub thread_id: String,
    pub subject: String,
    pub status: String, // "waiting" | "replied" | "expired" | "failed"
    pub created_at: String,
    pub updated_at: String,
    pub expires_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_preview: Option<String>,
}

fn default_realtime_output_gain() -> f32 {
    crate::config::DEFAULT_REALTIME_OUTPUT_GAIN
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceSubsystemState {
    pub vad_backend: String,
    pub stt_engine: String,
    pub stt_available: bool,
    pub stt_detail: String,
    pub tts_engine: String,
    pub tts_available: bool,
    pub tts_detail: String,
    pub pipeline_mode: String,
    #[serde(default)]
    pub realtime_configured: bool,
    pub realtime_status: String,
    pub realtime_voice: String,
    #[serde(default = "default_realtime_output_gain")]
    pub realtime_output_gain: f32,
    pub realtime_last_fallback_reason: Option<String>,
}

impl Default for VoiceSubsystemState {
    fn default() -> Self {
        Self {
            vad_backend: "energy_fallback".to_string(),
            stt_engine: "unconfigured".to_string(),
            stt_available: false,
            stt_detail: "Not initialized".to_string(),
            tts_engine: "unconfigured".to_string(),
            tts_available: false,
            tts_detail: "Not initialized".to_string(),
            pipeline_mode: "local".to_string(),
            realtime_configured: false,
            realtime_status: "inactive".to_string(),
            realtime_voice: "Tina".to_string(),
            realtime_output_gain: default_realtime_output_gain(),
            realtime_last_fallback_reason: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceHealthItem {
    pub name: String,
    pub status: String, // ok | degraded | offline | mock
    pub detail: String,
    pub updated_at: String,
}

impl ServiceHealthItem {
    pub fn new(name: impl Into<String>, status: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status: status.into(),
            detail: detail.into(),
            updated_at: iso_utc(None),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DialogueSnapshot {
    pub fsm_state: String,
    pub fsm_state_since: String,
    pub fsm_duration_sec: f64,
    pub active_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_turn: Option<ActiveTurnSnapshot>,
    pub mode: String,
    pub turn_count: u32,
    pub continuation_score: f32,
    pub follow_up_window_sec: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_close_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_thread_id: Option<String>,
    #[serde(default)]
    pub thread_turns: u32,
    #[serde(default)]
    pub thread_effective_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_idle_sec: Option<f64>,
    #[serde(default)]
    pub pending_memory_turns: u32,
    #[serde(default)]
    pub consolidating: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_consolidated_at_ms: Option<i64>,
    pub latencies: LatencyMetrics,
    pub transcript: Vec<TranscriptEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OpenCodeSnapshot {
    pub transport: String,
    pub connected: bool,
    pub authenticated: bool,
    pub opencode_api_key_set: bool,
    pub alibaba_api_key_set: bool,
    pub workspace_id: String,
    pub status: String,
    pub account_info: String,
    pub account: String,
    pub provider: String,
    pub working_model: String,
    pub realtime_model: String,
    pub reasoning_effort: String,
    pub tool_choice: String,
    pub tasks: Vec<BackgroundTaskRecord>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusSnapshot {
    pub status: String,
    pub ready: bool,
    pub demo_mode: bool,
    pub admin_auth_required: bool,
    pub updated_at: String,
    pub uptime_sec: f64,
    pub station: StationState,
    pub voice: VoiceSubsystemState,
    pub dialogue: DialogueSnapshot,
    pub approvals: Vec<ApprovalRecord>,
    pub user_inputs: Vec<UserInputRequestRecord>,
    pub media: MediaSubsystemState,
    pub opencode: OpenCodeSnapshot,
    pub t3_watches: Vec<T3WatchRecord>,
    pub services: Vec<ServiceHealthItem>,
    pub config: serde_json::Value,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum ActivityEvent {
    ActiveTurn(Option<ActiveTurnSnapshot>),
    TranscriptAppend(TranscriptEntry),
    Tasks(Vec<BackgroundTaskRecord>),
    T3Watches(Vec<T3WatchRecord>),
    Approvals(Vec<ApprovalRecord>),
    UserInputs(Vec<UserInputRequestRecord>),
}

struct StateInner {
    started_at: Instant,
    demo_mode: bool,
    max_transcript: usize,
    station: StationState,
    fsm_state: String,
    fsm_state_since: String,
    fsm_state_instant: Instant,
    active_turn_id: Option<String>,
    active_turn: Option<ActiveTurnSnapshot>,
    dialogue_mode: String,
    dialogue_turn_count: u32,
    dialogue_continuation_score: f32,
    dialogue_follow_up_window_sec: f32,
    dialogue_last_close_reason: Option<String>,
    latencies: LatencyMetrics,
    transcript: VecDeque<TranscriptEntry>,
    approvals: HashMap<String, ApprovalRecord>,
    approval_waiters: HashMap<String, oneshot::Sender<bool>>,
    demo_approvals: HashMap<String, ApprovalRecord>,
    user_inputs: HashMap<String, UserInputRequestRecord>,
    user_input_waiters: HashMap<String, oneshot::Sender<HashMap<String, Vec<String>>>>,
    media: MediaSubsystemState,
    playback_settings: MediaPlaybackSettings,
    voice: VoiceSubsystemState,
    opencode_transport: String,
    opencode_connected: bool,
    opencode_authenticated: bool,
    opencode_api_key_set: bool,
    alibaba_api_key_set: bool,
    opencode_workspace_id: String,
    opencode_status: String,
    opencode_account_info: String,
    opencode_provider: String,
    opencode_working_model: String,
    opencode_realtime_model: String,
    opencode_reasoning_effort: String,
    opencode_tool_choice: String,
    tasks: HashMap<String, BackgroundTaskRecord>,
    task_seq: HashMap<String, u64>,
    next_task_seq: u64,
    t3_watches: HashMap<String, T3WatchRecord>,
    service_order: Vec<String>,
    services: HashMap<String, ServiceHealthItem>,
}

#[derive(Clone)]
pub struct StateStore {
    inner: Arc<RwLock<StateInner>>,
    led_tx: broadcast::Sender<LedPanelState>,
    activity_tx: broadcast::Sender<ActivityEvent>,
}

impl StateStore {
    pub fn new(demo_mode: bool) -> Self {
        let initial_services = [
            ServiceHealthItem::new("engram-core", "ok", "HTTP and orchestrator running"),
            ServiceHealthItem::new("pulsar", "offline", "Not configured"),
            ServiceHealthItem::new("opencode-server", "offline", "Not started"),
            ServiceHealthItem::new("voice-pipeline", "degraded", "Voice backends not initialized"),
            ServiceHealthItem::new("music-assistant", "offline", "Not probed yet"),
            ServiceHealthItem::new("browser-audio-bridge", "offline", "Not probed yet"),
        ];
        let mut service_order = Vec::with_capacity(initial_services.len());
        let mut services = HashMap::new();
        for svc in initial_services {
            service_order.push(svc.name.clone());
            services.insert(svc.name.clone(), svc);
        }

        let now = Instant::now();
        let mut inner = StateInner {
            started_at: now,
            demo_mode,
            max_transcript: MAX_TRANSCRIPT_ENTRIES,
            station: StationState::default(),
            fsm_state: "IDLE".to_string(),
            fsm_state_since: iso_utc(None),
            fsm_state_instant: now,
            active_turn_id: None,
            active_turn: None,
            dialogue_mode: "continuous".to_string(),
            dialogue_turn_count: 0,
            dialogue_continuation_score: 0.0,
            dialogue_follow_up_window_sec: 4.0,
            dialogue_last_close_reason: None,
            latencies: LatencyMetrics::default(),
            transcript: VecDeque::with_capacity(MAX_TRANSCRIPT_ENTRIES),
            approvals: HashMap::new(),
            approval_waiters: HashMap::new(),
            demo_approvals: HashMap::new(),
            user_inputs: HashMap::new(),
            user_input_waiters: HashMap::new(),
            media: MediaSubsystemState::default(),
            playback_settings: MediaPlaybackSettings::default(),
            voice: VoiceSubsystemState::default(),
            opencode_transport: "managed".to_string(),
            opencode_connected: false,
            opencode_authenticated: false,
            opencode_api_key_set: false,
            alibaba_api_key_set: false,
            opencode_workspace_id: String::new(),
            opencode_status: "stopped".to_string(),
            opencode_account_info: String::new(),
            opencode_provider: crate::config::DEFAULT_OPENCODE_PROVIDER.to_string(),
            opencode_working_model: crate::config::DEFAULT_OPENCODE_WORKING_MODEL.to_string(),
            opencode_realtime_model: crate::config::DEFAULT_REALTIME_MODEL.to_string(),
            opencode_reasoning_effort: crate::config::DEFAULT_OPENCODE_INTERACTIVE_EFFORT
                .to_string(),
            opencode_tool_choice: "auto".to_string(),
            tasks: HashMap::new(),
            task_seq: HashMap::new(),
            next_task_seq: 1,
            t3_watches: HashMap::new(),
            service_order,
            services,
        };
        if demo_mode {
            Self::init_demo_approvals(&mut inner);
        }
        let (led_tx, _) = broadcast::channel(64);
        let (activity_tx, _) = broadcast::channel(128);
        Self {
            inner: Arc::new(RwLock::new(inner)),
            led_tx,
            activity_tx,
        }
    }

    fn init_demo_approvals(inner: &mut StateInner) {
        if !inner.demo_approvals.is_empty() {
            return;
        }
        let now = Utc::now();
        inner.demo_approvals.insert(
            "demo-appr-1".to_string(),
            ApprovalRecord {
                approval_id: "demo-appr-1".to_string(),
                action: "Перезапустить локальный сервис music-assistant".to_string(),
                initiator: "voice_main (OpenCode)".to_string(),
                status: "pending".to_string(),
                created_at: iso_utc(Some(now - ChronoDuration::seconds(3))),
                expires_at: iso_utc(Some(now + ChronoDuration::seconds(120))),
                resolved_at: None,
                resolved_by: None,
            },
        );
        inner.demo_approvals.insert(
            "demo-appr-2".to_string(),
            ApprovalRecord {
                approval_id: "demo-appr-2".to_string(),
                action: "Очистить временный кеш аудиофайлов (/tmp/engram-cache)".to_string(),
                initiator: "worker_cleanup".to_string(),
                status: "approved".to_string(),
                created_at: iso_utc(Some(now - ChronoDuration::minutes(4))),
                expires_at: iso_utc(Some(now - ChronoDuration::seconds(225))),
                resolved_at: Some(iso_utc(Some(now - ChronoDuration::seconds(232)))),
                resolved_by: Some("voice".to_string()),
            },
        );
    }

    // --- Station, Media, Voice, OpenCode state mutators ---

    pub fn update_station<F: FnOnce(&mut StationState)>(&self, f: F) {
        let maybe_published = {
            let mut g = self.inner.write().unwrap();
            let prev = g.station.led_panel.clone();
            f(&mut g.station);
            g.station.led_panel.voice_state = g.station.led_state.clone();
            g.station.led_panel.mic_muted = g.station.mic_muted;
            if g.station.led_panel != prev {
                g.station.led_panel.seq = prev.seq + 1;
                g.station.led_panel.updated_at = iso_utc(None);
                Some(g.station.led_panel.clone())
            } else {
                None
            }
        };
        if let Some(led) = maybe_published {
            let _ = self.led_tx.send(led);
        }
    }

    pub fn subscribe_led(&self) -> broadcast::Receiver<LedPanelState> {
        self.led_tx.subscribe()
    }

    pub fn led_panel_snapshot(&self, demo: Option<&str>) -> LedPanelState {
        let g = self.inner.read().unwrap();
        let should_demo = demo == Some("degraded") || (demo.is_none() && g.demo_mode);
        if should_demo {
            Self::build_demo_led_panel()
        } else {
            g.station.led_panel.clone()
        }
    }

    fn build_demo_led_panel() -> LedPanelState {
        LedPanelState {
            synced: false,
            source: "demo".to_string(),
            on: true,
            brightness: 0.75,
            color_brightness: 1.0,
            rgb: [1.0, 1.0, 1.0],
            effect: "Plasma".to_string(),
            led_speed: 0.45,
            music_visualization: "All styles".to_string(),
            voice_indication: true,
            illuminance_lx: Some(420.0),
            voice_state: "red_muted".to_string(),
            mic_muted: true,
            volume: Some(0.30),
            media_playing: false,
            seq: 1,
            updated_at: iso_utc(None),
            ..LedPanelState::default()
        }
    }

    pub fn update_media<F: FnOnce(&mut MediaSubsystemState)>(&self, f: F) {
        let mut g = self.inner.write().unwrap();
        f(&mut g.media);
    }

    pub fn media_playback_settings(&self) -> MediaPlaybackSettings {
        self.inner.read().unwrap().playback_settings
    }

    pub fn browser_audio_active(&self) -> Option<bool> {
        self.inner.read().unwrap().media.browser_audio_active
    }

    /// Returns `true` when media audio is currently playing or streaming on Station 2
    /// according to the live `MediaSubsystemState` or real-time ESPHome `MediaPlayerState::PLAYING`
    /// (no polling or external I/O).
    pub fn is_station_media_audible(&self) -> bool {
        let g = self.inner.read().unwrap();
        if g.media.browser_streaming && g.media.browser_audio_active == Some(false) {
            return false;
        }
        g.media.browser_streaming
            || g.media.playback_state.eq_ignore_ascii_case("playing")
            || g.station.led_panel.media_playing
    }

    pub fn is_announce_or_ducking_active(&self) -> bool {
        let g = self.inner.read().unwrap();
        g.media.ducking_active
            || g.station.announce_status == "playing"
            || matches!(
                g.station.led_state.as_str(),
                "listening" | "thinking" | "speaking"
            )
            || !g.fsm_state.eq_ignore_ascii_case("IDLE")
    }

    /// Atomically finalize an announcement under the state write lock.
    /// Returns `true` only when `!start_conversation`, `fsm_state == "IDLE"`, and
    /// `station.led_state != "listening"` (no concurrent `on_voice_start` wake in progress),
    /// resetting `led_state = "idle"` and `media.ducking_active = false` atomically.
    pub fn finish_announce_if_idle(&self, start_conversation: bool) -> bool {
        let mut should_release_ducking = false;
        let maybe_published = {
            let mut g = self.inner.write().unwrap();
            let prev = g.station.led_panel.clone();
            g.station.announce_status = "idle".to_string();
            if start_conversation {
                g.station.led_state = "listening".to_string();
            } else if g.fsm_state.eq_ignore_ascii_case("IDLE")
                && g.station.led_state != "listening"
            {
                g.station.led_state = "idle".to_string();
                g.media.ducking_active = false;
                should_release_ducking = true;
            }
            g.station.led_panel.voice_state = g.station.led_state.clone();
            g.station.led_panel.mic_muted = g.station.mic_muted;
            if g.station.led_panel != prev {
                g.station.led_panel.seq = prev.seq + 1;
                g.station.led_panel.updated_at = iso_utc(None);
                Some(g.station.led_panel.clone())
            } else {
                None
            }
        };
        if let Some(led) = maybe_published {
            let _ = self.led_tx.send(led);
        }
        should_release_ducking
    }

    pub fn set_media_playback_settings(&self, settings: MediaPlaybackSettings) {
        let mut g = self.inner.write().unwrap();
        g.playback_settings = settings;
        g.media.playback_mode = settings.mode.as_str().to_string();
        g.media.browser_music_service = settings.browser_music_service.as_str().to_string();
        g.media.browser_music_service_url = settings
            .browser_music_service
            .service_url()
            .map(str::to_string);
    }

    pub fn update_voice<F: FnOnce(&mut VoiceSubsystemState)>(&self, f: F) {
        let mut g = self.inner.write().unwrap();
        f(&mut g.voice);
    }

    pub fn set_opencode_transport(&self, transport: impl Into<String>) {
        self.inner.write().unwrap().opencode_transport = transport.into();
    }

    pub fn set_opencode_state(
        &self,
        connected: bool,
        authenticated: bool,
        status: impl Into<String>,
        account_info: impl Into<String>,
    ) {
        let mut g = self.inner.write().unwrap();
        g.opencode_connected = connected;
        g.opencode_authenticated = authenticated;
        g.opencode_status = status.into();
        g.opencode_account_info = account_info.into();
    }

    pub fn set_opencode_authenticated(&self, authenticated: bool) {
        self.inner.write().unwrap().opencode_authenticated = authenticated;
    }

    pub fn set_opencode_credentials_status(
        &self,
        opencode_api_key_set: bool,
        alibaba_api_key_set: bool,
        workspace_id: impl Into<String>,
    ) {
        let mut g = self.inner.write().unwrap();
        g.opencode_api_key_set = opencode_api_key_set;
        g.alibaba_api_key_set = alibaba_api_key_set;
        g.opencode_workspace_id = workspace_id.into();
        g.voice.realtime_configured = alibaba_api_key_set;
    }

    pub fn is_alibaba_api_key_set(&self) -> bool {
        self.inner.read().unwrap().alibaba_api_key_set
    }

    pub fn opencode_credentials_status(&self) -> (bool, bool, String, String) {
        let g = self.inner.read().unwrap();
        (
            g.opencode_api_key_set,
            g.alibaba_api_key_set,
            g.opencode_workspace_id.clone(),
            g.opencode_status.clone(),
        )
    }

    pub fn set_opencode_metadata(
        &self,
        provider: impl Into<String>,
        working_model: impl Into<String>,
        realtime_model: impl Into<String>,
        reasoning_effort: impl Into<String>,
        tool_choice: impl Into<String>,
    ) {
        let mut g = self.inner.write().unwrap();
        g.opencode_provider = provider.into();
        g.opencode_working_model = working_model.into();
        g.opencode_realtime_model = realtime_model.into();
        g.opencode_reasoning_effort = reasoning_effort.into();
        g.opencode_tool_choice = tool_choice.into();
    }

    pub fn set_service_health(
        &self,
        name: impl Into<String>,
        status: impl Into<String>,
        detail: impl Into<String>,
    ) {
        let name = name.into();
        let mut g = self.inner.write().unwrap();
        if !g.services.contains_key(&name) {
            g.service_order.push(name.clone());
        }
        g.services
            .insert(name.clone(), ServiceHealthItem::new(name, status, detail));
    }

    // --- FSM & Dialogue ---

    pub fn fsm_state(&self) -> String {
        self.inner.read().unwrap().fsm_state.clone()
    }

    pub fn subscribe_activity(&self) -> broadcast::Receiver<ActivityEvent> {
        self.activity_tx.subscribe()
    }

    fn sorted_approvals_inner(g: &StateInner) -> Vec<ApprovalRecord> {
        let mut approvals: Vec<ApprovalRecord> = g.approvals.values().cloned().collect();
        approvals.sort_by(|a, b| {
            let pa = if a.status == "pending" { 0 } else { 1 };
            let pb = if b.status == "pending" { 0 } else { 1 };
            pa.cmp(&pb).then_with(|| a.created_at.cmp(&b.created_at))
        });
        approvals
    }

    fn sorted_user_inputs_inner(g: &StateInner) -> Vec<UserInputRequestRecord> {
        let mut list: Vec<UserInputRequestRecord> = g.user_inputs.values().cloned().collect();
        list.sort_by(|a, b| {
            let pa = if a.status == "pending" { 0 } else { 1 };
            let pb = if b.status == "pending" { 0 } else { 1 };
            pa.cmp(&pb).then_with(|| a.created_at.cmp(&b.created_at))
        });
        list
    }

    fn sorted_tasks_inner(g: &StateInner) -> Vec<BackgroundTaskRecord> {
        let mut tasks: Vec<BackgroundTaskRecord> = g.tasks.values().cloned().collect();
        tasks.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.task_id.cmp(&a.task_id))
        });
        tasks
    }

    fn sorted_t3_watches_inner(g: &StateInner) -> Vec<T3WatchRecord> {
        let mut watches: Vec<T3WatchRecord> = g.t3_watches.values().cloned().collect();
        watches.sort_by(|a, b| {
            let pa = if a.status == "waiting" { 0 } else { 1 };
            let pb = if b.status == "waiting" { 0 } else { 1 };
            pa.cmp(&pb).then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        watches
    }

    pub fn activity_snapshot(&self, demo: Option<&str>) -> serde_json::Value {
        let should_demo = {
            let g = self.inner.read().unwrap();
            demo == Some("degraded") || (demo.is_none() && g.demo_mode)
        };
        if should_demo {
            let full = self.build_demo_degraded_snapshot(None, false);
            return serde_json::json!({
                "dialogue": full["dialogue"],
                "tasks": full["opencode"]["tasks"],
                "t3_watches": full["t3_watches"],
                "approvals": full["approvals"],
                "user_inputs": full["user_inputs"],
            });
        }
        let g = self.inner.read().unwrap();
        let fsm_duration_sec = (g.fsm_state_instant.elapsed().as_secs_f64() * 10.0).round() / 10.0;
        let dialogue = DialogueSnapshot {
            fsm_state: g.fsm_state.clone(),
            fsm_state_since: g.fsm_state_since.clone(),
            fsm_duration_sec,
            active_turn_id: g.active_turn_id.clone(),
            active_turn: g.active_turn.clone(),
            mode: g.dialogue_mode.clone(),
            turn_count: g.dialogue_turn_count,
            continuation_score: g.dialogue_continuation_score,
            follow_up_window_sec: g.dialogue_follow_up_window_sec,
            last_close_reason: g.dialogue_last_close_reason.clone(),
            voice_thread_id: None,
            thread_turns: 0,
            thread_effective_tokens: 0,
            thread_idle_sec: None,
            pending_memory_turns: 0,
            consolidating: false,
            last_consolidated_at_ms: None,
            latencies: g.latencies.clone(),
            transcript: g.transcript.iter().cloned().collect(),
        };
        serde_json::json!({
            "dialogue": dialogue,
            "tasks": Self::sorted_tasks_inner(&g),
            "t3_watches": Self::sorted_t3_watches_inner(&g),
            "approvals": Self::sorted_approvals_inner(&g),
            "user_inputs": Self::sorted_user_inputs_inner(&g),
        })
    }

    pub fn set_dialogue_metrics(
        &self,
        mode: &str,
        turn_count: u32,
        continuation_score: f32,
        follow_up_window_sec: f32,
        last_close_reason: Option<String>,
    ) {
        let mut g = self.inner.write().unwrap();
        g.dialogue_mode = mode.to_string();
        g.dialogue_turn_count = turn_count;
        g.dialogue_continuation_score = continuation_score;
        g.dialogue_follow_up_window_sec = follow_up_window_sec;
        g.dialogue_last_close_reason = last_close_reason;
    }

    pub fn set_fsm_state(&self, state: &str, active_turn_id: Option<Option<String>>) {
        let cleared_turn = {
            let mut g = self.inner.write().unwrap();
            if state != g.fsm_state {
                g.fsm_state = state.to_string();
                g.fsm_state_since = iso_utc(None);
                g.fsm_state_instant = Instant::now();
            }
            if state == "IDLE" {
                g.active_turn_id = None;
                g.active_turn.take().is_some()
            } else {
                if let Some(turn) = active_turn_id {
                    g.active_turn_id = turn;
                }
                false
            }
        };
        if cleared_turn {
            let _ = self.activity_tx.send(ActivityEvent::ActiveTurn(None));
        }
    }

    pub fn set_active_turn(&self, turn: Option<ActiveTurnSnapshot>) {
        let published = {
            let mut g = self.inner.write().unwrap();
            let normalized = turn.map(|mut t| {
                t.enforce_caps();
                t
            });
            g.active_turn_id = normalized.as_ref().map(|t| t.turn_id.clone());
            g.active_turn = normalized.clone();
            normalized
        };
        let _ = self.activity_tx.send(ActivityEvent::ActiveTurn(published));
    }

    pub fn update_active_turn<F: FnOnce(&mut ActiveTurnSnapshot)>(&self, f: F) {
        let published = {
            let mut g = self.inner.write().unwrap();
            let Some(ref mut turn) = g.active_turn else {
                return;
            };
            f(turn);
            turn.enforce_caps();
            Some(turn.clone())
        };
        let _ = self.activity_tx.send(ActivityEvent::ActiveTurn(published));
    }

    pub fn clear_active_turn(&self) {
        let had = {
            let mut g = self.inner.write().unwrap();
            g.active_turn_id = None;
            g.active_turn.take().is_some()
        };
        if had {
            let _ = self.activity_tx.send(ActivityEvent::ActiveTurn(None));
        }
    }

    pub fn active_turn_snapshot(&self) -> Option<ActiveTurnSnapshot> {
        self.inner.read().unwrap().active_turn.clone()
    }

    pub fn ensure_active_turn(&self, turn_id: &str, phase: &str) {
        let published = {
            let mut g = self.inner.write().unwrap();
            if g.active_turn.is_some() {
                return;
            }
            let turn = ActiveTurnSnapshot {
                turn_id: turn_id.to_string(),
                phase: phase.to_string(),
                started_at: unix_ms_now(),
                reasoning_text: String::new(),
                steps: Vec::new(),
                partial_reply: String::new(),
            };
            g.active_turn_id = Some(turn.turn_id.clone());
            g.active_turn = Some(turn.clone());
            Some(turn)
        };
        let _ = self.activity_tx.send(ActivityEvent::ActiveTurn(published));
    }

    pub fn upsert_active_turn_step(
        &self,
        step_id: &str,
        kind: ThinkingStepKind,
        label: &str,
        detail: Option<String>,
        phase: Option<&str>,
    ) {
        self.update_active_turn(|t| {
            if let Some(p) = phase {
                if t.phase != "waiting_approval" && t.phase != "responding" {
                    t.phase = p.to_string();
                }
            }
            if let Some(existing) = t.steps.iter_mut().find(|s| s.id == step_id) {
                existing.label = label.to_string();
                if detail.is_some() {
                    existing.detail = detail;
                }
            } else {
                t.steps.push(ThinkingStep {
                    id: step_id.to_string(),
                    kind,
                    label: label.to_string(),
                    detail,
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

    pub fn complete_active_turn_step(
        &self,
        step_id: Option<&str>,
        kind: Option<ThinkingStepKind>,
        label: Option<&str>,
        detail: Option<String>,
        is_failed: bool,
        next_phase: Option<&str>,
    ) {
        self.update_active_turn(|t| {
            let now = unix_ms_now();
            let next_status = if is_failed {
                ThinkingStepStatus::Failed
            } else {
                ThinkingStepStatus::Completed
            };
            let idx = step_id
                .filter(|id| !id.is_empty())
                .and_then(|id| {
                    t.steps
                        .iter()
                        .rposition(|s| s.id == id && s.status == ThinkingStepStatus::Running)
                })
                .or_else(|| {
                    label.and_then(|lbl| {
                        t.steps
                            .iter()
                            .rposition(|s| s.label == lbl && s.status == ThinkingStepStatus::Running)
                    })
                })
                .or_else(|| {
                    kind.as_ref().and_then(|k| {
                        t.steps
                            .iter()
                            .rposition(|s| &s.kind == k && s.status == ThinkingStepStatus::Running)
                    })
                });
            if let Some(i) = idx {
                let step = &mut t.steps[i];
                step.status = next_status;
                step.finished_at = Some(now);
                step.duration_ms = Some(now.saturating_sub(step.started_at));
                if let Some(d) = detail {
                    step.detail = Some(d);
                }
            } else if let Some(lbl) = label {
                let id = step_id
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("step-{}", t.steps.len() + 1));
                t.steps.push(ThinkingStep {
                    id,
                    kind: kind.unwrap_or(ThinkingStepKind::Tool),
                    label: lbl.to_string(),
                    detail,
                    args_json: None,
                    result_preview: None,
                    command: None,
                    exit_code: None,
                    error: None,
                    status: next_status,
                    started_at: now,
                    finished_at: Some(now),
                    duration_ms: Some(0),
                });
            }
            if let Some(p) = next_phase {
                if t.phase != "responding" && t.phase != "waiting_approval" {
                    t.phase = p.to_string();
                }
            }
        });
    }

    pub fn append_active_turn_partial_reply(&self, delta: &str, fallback_turn_id: &str) {
        if delta.is_empty() {
            return;
        }
        let published = {
            let mut g = self.inner.write().unwrap();
            let now = unix_ms_now();
            let turn = g.active_turn.get_or_insert_with(|| ActiveTurnSnapshot {
                turn_id: fallback_turn_id.to_string(),
                phase: "responding".to_string(),
                started_at: now,
                reasoning_text: String::new(),
                steps: Vec::new(),
                partial_reply: String::new(),
            });
            turn.phase = "responding".to_string();
            turn.partial_reply.push_str(delta);
            for step in &mut turn.steps {
                if step.kind == ThinkingStepKind::Reasoning
                    && step.status == ThinkingStepStatus::Running
                {
                    step.status = ThinkingStepStatus::Completed;
                    step.finished_at = Some(now);
                    step.duration_ms = Some(now.saturating_sub(step.started_at));
                }
            }
            turn.enforce_caps();
            let snapshot = turn.clone();
            g.active_turn_id = Some(snapshot.turn_id.clone());
            Some(snapshot)
        };
        let _ = self.activity_tx.send(ActivityEvent::ActiveTurn(published));
    }

    pub fn set_active_turn_partial_reply(&self, text: &str, fallback_turn_id: &str) {
        if text.is_empty() {
            return;
        }
        let published = {
            let mut g = self.inner.write().unwrap();
            let now = unix_ms_now();
            let turn = g.active_turn.get_or_insert_with(|| ActiveTurnSnapshot {
                turn_id: fallback_turn_id.to_string(),
                phase: "responding".to_string(),
                started_at: now,
                reasoning_text: String::new(),
                steps: Vec::new(),
                partial_reply: String::new(),
            });
            turn.phase = "responding".to_string();
            turn.partial_reply = text.to_string();
            turn.enforce_caps();
            let snapshot = turn.clone();
            g.active_turn_id = Some(snapshot.turn_id.clone());
            Some(snapshot)
        };
        let _ = self.activity_tx.send(ActivityEvent::ActiveTurn(published));
    }

    fn push_transcript_entry(&self, entry: TranscriptEntry) -> TranscriptEntry {
        {
            let mut g = self.inner.write().unwrap();
            if g.transcript.len() >= g.max_transcript {
                g.transcript.pop_front();
            }
            g.transcript.push_back(entry.clone());
            while g
                .transcript
                .front()
                .is_some_and(|e| e.kind == TranscriptKind::ThreadDivider)
            {
                g.transcript.pop_front();
            }
        }
        let _ = self
            .activity_tx
            .send(ActivityEvent::TranscriptAppend(entry.clone()));
        entry
    }

    pub fn add_transcript(
        &self,
        role: &str,
        text: impl Into<String>,
        latency_ms: Option<f64>,
    ) -> TranscriptEntry {
        self.add_transcript_with_meta(None, None, role, text, latency_ms)
    }

    pub fn add_transcript_with_meta(
        &self,
        id: Option<String>,
        created_at_ms: Option<i64>,
        role: &str,
        text: impl Into<String>,
        latency_ms: Option<f64>,
    ) -> TranscriptEntry {
        let entry = TranscriptEntry {
            id: id.unwrap_or_else(new_message_id),
            role: role.to_string(),
            text: text.into(),
            timestamp: iso_utc(created_at_ms.and_then(DateTime::from_timestamp_millis)),
            latency_ms: latency_ms.map(|v| (v * 10.0).round() / 10.0),
            turn_id: None,
            kind: TranscriptKind::Message,
            reasoning_summary: None,
            thinking: Vec::new(),
            task_ref: None,
            choices: None,
        };
        self.push_transcript_entry(entry)
    }

    pub fn add_assistant_transcript(
        &self,
        text: impl Into<String>,
        latency_ms: Option<f64>,
        turn_id: Option<String>,
        reasoning_summary: Option<String>,
        thinking: Vec<ThinkingStep>,
    ) -> TranscriptEntry {
        self.add_assistant_transcript_with_choices(
            text,
            latency_ms,
            turn_id,
            reasoning_summary,
            thinking,
            None,
        )
    }

    pub fn add_assistant_transcript_with_choices(
        &self,
        text: impl Into<String>,
        latency_ms: Option<f64>,
        turn_id: Option<String>,
        reasoning_summary: Option<String>,
        thinking: Vec<ThinkingStep>,
        choices: Option<TranscriptChoices>,
    ) -> TranscriptEntry {
        self.add_assistant_transcript_with_meta(
            None,
            None,
            text,
            latency_ms,
            turn_id,
            reasoning_summary,
            thinking,
            choices,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_assistant_transcript_with_meta(
        &self,
        id: Option<String>,
        created_at_ms: Option<i64>,
        text: impl Into<String>,
        latency_ms: Option<f64>,
        turn_id: Option<String>,
        reasoning_summary: Option<String>,
        mut thinking: Vec<ThinkingStep>,
        choices: Option<TranscriptChoices>,
    ) -> TranscriptEntry {
        let capped_reasoning = reasoning_summary
            .map(|s| truncate_utf8_bytes(s.trim(), 8192))
            .filter(|s| !s.is_empty());
        if thinking.len() > 24 {
            let drain_count = thinking.len() - 24;
            thinking.drain(0..drain_count);
        }
        let entry = TranscriptEntry {
            id: id.unwrap_or_else(new_message_id),
            role: "assistant".to_string(),
            text: text.into(),
            timestamp: iso_utc(created_at_ms.and_then(DateTime::from_timestamp_millis)),
            latency_ms: latency_ms.map(|v| (v * 10.0).round() / 10.0),
            turn_id,
            kind: TranscriptKind::Message,
            reasoning_summary: capped_reasoning,
            thinking,
            task_ref: None,
            choices,
        };
        self.push_transcript_entry(entry)
    }

    pub fn add_event_transcript(
        &self,
        kind: TranscriptKind,
        text: impl Into<String>,
        task_ref: TaskEventRef,
    ) -> TranscriptEntry {
        self.add_event_transcript_with_meta(None, None, kind, text, task_ref, None)
    }

    pub fn add_event_transcript_with_meta(
        &self,
        id: Option<String>,
        created_at_ms: Option<i64>,
        kind: TranscriptKind,
        text: impl Into<String>,
        task_ref: TaskEventRef,
        reasoning_summary: Option<String>,
    ) -> TranscriptEntry {
        let capped_reasoning = reasoning_summary
            .map(|s| truncate_utf8_bytes(s.trim(), 8192))
            .filter(|s| !s.is_empty());
        let entry = TranscriptEntry {
            id: id.unwrap_or_else(new_message_id),
            role: "system".to_string(),
            text: text.into(),
            timestamp: iso_utc(created_at_ms.and_then(DateTime::from_timestamp_millis)),
            latency_ms: None,
            turn_id: None,
            kind,
            reasoning_summary: capped_reasoning,
            thinking: Vec::new(),
            task_ref: Some(task_ref),
            choices: None,
        };
        self.push_transcript_entry(entry)
    }

    pub fn add_system_notice_with_meta(
        &self,
        id: Option<String>,
        created_at_ms: Option<i64>,
        text: impl Into<String>,
    ) -> TranscriptEntry {
        let entry = TranscriptEntry {
            id: id.unwrap_or_else(new_message_id),
            role: "system".to_string(),
            text: text.into(),
            timestamp: iso_utc(created_at_ms.and_then(DateTime::from_timestamp_millis)),
            latency_ms: None,
            turn_id: None,
            kind: TranscriptKind::SystemNotice,
            reasoning_summary: None,
            thinking: Vec::new(),
            task_ref: None,
            choices: None,
        };
        self.push_transcript_entry(entry)
    }

    pub fn update_transcript_text(&self, id: &str, new_text: impl Into<String>) -> bool {
        let mut g = self.inner.write().unwrap();
        if let Some(entry) = g.transcript.iter_mut().rev().find(|e| e.id == id) {
            entry.text = new_text.into();
            return true;
        }
        false
    }

    /// Append a `"Новый тред"` visual divider without wiping visible history.
    /// No-ops on an empty feed and updates an existing trailing divider in-place so repeated
    /// rotations of an empty thread never create consecutive divider lines.
    pub fn add_thread_divider(
        &self,
        thread_id: Option<&str>,
        created_at_ms: Option<i64>,
    ) -> Option<TranscriptEntry> {
        let id = thread_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(thread_divider_id)
            .unwrap_or_else(|| format!("divider-{}", Uuid::new_v4().simple()));
        let timestamp = iso_utc(created_at_ms.and_then(DateTime::from_timestamp_millis));
        let entry = TranscriptEntry {
            id,
            role: "system".to_string(),
            text: THREAD_DIVIDER_LABEL.to_string(),
            timestamp,
            latency_ms: None,
            turn_id: None,
            kind: TranscriptKind::ThreadDivider,
            reasoning_summary: None,
            thinking: Vec::new(),
            task_ref: None,
            choices: None,
        };

        let broadcast_entry = {
            let mut g = self.inner.write().unwrap();
            if g.transcript.is_empty() {
                return None;
            }
            if let Some(last) = g.transcript.back_mut() {
                if last.kind == TranscriptKind::ThreadDivider {
                    last.id = entry.id.clone();
                    last.timestamp = entry.timestamp.clone();
                    return None;
                }
            }
            if g.transcript.len() >= g.max_transcript {
                g.transcript.pop_front();
            }
            g.transcript.push_back(entry.clone());
            while g
                .transcript
                .front()
                .is_some_and(|e| e.kind == TranscriptKind::ThreadDivider)
            {
                g.transcript.pop_front();
            }
            entry
        };

        let _ = self
            .activity_tx
            .send(ActivityEvent::TranscriptAppend(broadcast_entry.clone()));
        Some(broadcast_entry)
    }

    pub fn clear_transcript(&self) {
        self.inner.write().unwrap().transcript.clear();
    }

    /// Boot-time hydration of the recent cross-thread transcript window (latest `max_transcript`
    /// entries, including attached `tool_calls`), inserting a `ThreadDivider` wherever `thread_id`
    /// transitions and at the end when `active_thread` has no messages yet after prior history.
    pub fn hydrate_transcript_from_db(
        &self,
        rows: Vec<crate::db::MessageWithToolCalls>,
        active_thread: Option<(&str, i64)>,
    ) {
        let mut g = self.inner.write().unwrap();
        g.transcript.clear();
        if rows.is_empty() {
            return;
        }

        let mut entries: Vec<TranscriptEntry> = Vec::with_capacity(rows.len() + 8);
        let mut prev_thread_id: Option<String> = None;

        for item in rows {
            let msg = item.message;
            if let Some(ref prev_tid) = prev_thread_id {
                if prev_tid != &msg.thread_id
                    && !entries
                        .last()
                        .is_some_and(|e| e.kind == TranscriptKind::ThreadDivider)
                {
                    entries.push(TranscriptEntry {
                        id: thread_divider_id(&msg.thread_id),
                        role: "system".to_string(),
                        text: THREAD_DIVIDER_LABEL.to_string(),
                        timestamp: iso_utc(DateTime::from_timestamp_millis(msg.created_at_ms)),
                        latency_ms: None,
                        turn_id: None,
                        kind: TranscriptKind::ThreadDivider,
                        reasoning_summary: None,
                        thinking: Vec::new(),
                        task_ref: None,
                        choices: None,
                    });
                }
            }
            prev_thread_id = Some(msg.thread_id.clone());

            let kind = match msg.kind.as_deref() {
                Some("task_event") => TranscriptKind::TaskEvent,
                Some("t3_watch") => TranscriptKind::T3Watch,
                Some("system_notice") => TranscriptKind::SystemNotice,
                Some("thread_divider") => TranscriptKind::ThreadDivider,
                _ => TranscriptKind::Message,
            };
            let latency_ms = msg.latency_json.as_deref().and_then(|raw| {
                serde_json::from_str::<serde_json::Value>(raw)
                    .ok()
                    .and_then(|v| v.get("total_ms").and_then(|m| m.as_f64()))
            });
            let choices = msg
                .choices_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<TranscriptChoices>(raw).ok());
            let task_ref = msg
                .task_ref_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<TaskEventRef>(raw).ok());
            let thinking: Vec<ThinkingStep> = item
                .tool_calls
                .into_iter()
                .take(24)
                .map(|tc| {
                    let step_kind = match tc.kind.as_deref() {
                        Some("command") => ThinkingStepKind::Command,
                        Some("reasoning") => ThinkingStepKind::Reasoning,
                        Some("approval") => ThinkingStepKind::Approval,
                        _ => ThinkingStepKind::Tool,
                    };
                    let status = match tc.status.as_str() {
                        "running" => ThinkingStepStatus::Running,
                        "failed" | "error" | "interrupted" => ThinkingStepStatus::Failed,
                        _ => ThinkingStepStatus::Completed,
                    };
                    let detail = tc
                        .args_json
                        .as_deref()
                        .filter(|s| !s.trim().is_empty() && s.trim() != "{}")
                        .or(tc.result_preview.as_deref())
                        .map(|s| truncate_utf8_bytes(s.trim(), 160));
                    ThinkingStep {
                        id: tc.call_id.unwrap_or_else(|| format!("tc-{}", tc.id)),
                        kind: step_kind,
                        label: tc.name,
                        detail,
                        args_json: tc.args_json,
                        result_preview: tc.result_preview,
                        command: None,
                        exit_code: None,
                        error: None,
                        status,
                        started_at: tc.started_at_ms.max(0) as u64,
                        finished_at: tc.finished_at_ms.map(|v| v.max(0) as u64),
                        duration_ms: tc.duration_ms.map(|v| v.max(0) as u64),
                    }
                })
                .collect();
            let ts = DateTime::from_timestamp_millis(msg.created_at_ms);
            entries.push(TranscriptEntry {
                id: msg.id,
                role: msg.role,
                text: msg.content,
                timestamp: iso_utc(ts),
                latency_ms,
                turn_id: msg.turn_id,
                kind,
                reasoning_summary: msg.reasoning_summary,
                thinking,
                task_ref,
                choices,
            });
        }

        if let (Some((active_tid, active_created_ms)), Some(ref last_tid)) =
            (active_thread, &prev_thread_id)
        {
            let active_tid = active_tid.trim();
            if !active_tid.is_empty()
                && last_tid != active_tid
                && !entries
                    .last()
                    .is_some_and(|e| e.kind == TranscriptKind::ThreadDivider)
            {
                entries.push(TranscriptEntry {
                    id: thread_divider_id(active_tid),
                    role: "system".to_string(),
                    text: THREAD_DIVIDER_LABEL.to_string(),
                    timestamp: iso_utc(DateTime::from_timestamp_millis(active_created_ms)),
                    latency_ms: None,
                    turn_id: None,
                    kind: TranscriptKind::ThreadDivider,
                    reasoning_summary: None,
                    thinking: Vec::new(),
                    task_ref: None,
                    choices: None,
                });
            }
        }

        let cap = g.max_transcript;
        let skip = entries.len().saturating_sub(cap);
        for entry in entries.into_iter().skip(skip) {
            if g.transcript.is_empty() && entry.kind == TranscriptKind::ThreadDivider {
                continue;
            }
            g.transcript.push_back(entry);
        }
    }

    pub fn record_latencies(
        &self,
        stt_ms: Option<f64>,
        llm_first_token_ms: Option<f64>,
        tts_first_audio_ms: Option<f64>,
        total_ms: Option<f64>,
    ) {
        let round1 = |v: f64| (v * 10.0).round() / 10.0;
        let mut g = self.inner.write().unwrap();
        if let Some(v) = stt_ms {
            g.latencies.stt_ms = Some(round1(v));
        }
        if let Some(v) = llm_first_token_ms {
            g.latencies.llm_first_token_ms = Some(round1(v));
        }
        if let Some(v) = tts_first_audio_ms {
            g.latencies.tts_first_audio_ms = Some(round1(v));
        }
        if let Some(v) = total_ms {
            g.latencies.total_ms = Some(round1(v));
        }
        g.latencies.updated_at = Some(iso_utc(None));
    }

    /// Atomically replace all latency fields for the current turn so stale metrics
    /// from earlier turns (or empty STT fallback runs) are never mixed together.
    pub fn set_turn_latencies(
        &self,
        stt_ms: Option<f64>,
        llm_first_token_ms: Option<f64>,
        tts_first_audio_ms: Option<f64>,
        total_ms: Option<f64>,
    ) {
        let round1 = |v: f64| (v * 10.0).round() / 10.0;
        let mut g = self.inner.write().unwrap();
        g.latencies.stt_ms = stt_ms.map(round1);
        g.latencies.llm_first_token_ms = llm_first_token_ms.map(round1);
        g.latencies.tts_first_audio_ms = tts_first_audio_ms.map(round1);
        g.latencies.tts_chunk_ms = tts_first_audio_ms.map(round1);
        g.latencies.total_ms = total_ms.map(round1);
        g.latencies.delegation_ms = None;
        g.latencies.updated_at = Some(iso_utc(None));
    }

    /// Record wall-clock latency for the most recent synthesized TTS chunk.
    pub fn record_tts_chunk_latency(&self, chunk_ms: f64) {
        let round1 = |v: f64| (v * 10.0).round() / 10.0;
        let mut g = self.inner.write().unwrap();
        g.latencies.tts_chunk_ms = Some(round1(chunk_ms));
        g.latencies.updated_at = Some(iso_utc(None));
    }

    /// Record latency for a Realtime WS turn while keeping local STT/LLM/TTS
    /// fields `None` so the UI continues displaying Realtime status.
    pub fn set_realtime_turn_latencies(&self, total_ms: Option<f64>, delegation_ms: Option<f64>) {
        let round1 = |v: f64| (v * 10.0).round() / 10.0;
        let mut g = self.inner.write().unwrap();
        g.latencies.stt_ms = None;
        g.latencies.llm_first_token_ms = None;
        g.latencies.tts_first_audio_ms = None;
        g.latencies.tts_chunk_ms = None;
        g.latencies.total_ms = total_ms.map(round1);
        g.latencies.delegation_ms = delegation_ms.map(round1);
        g.latencies.updated_at = Some(iso_utc(None));
    }

    /// Record completed OpenCode delegation latency on a Realtime WS turn without
    /// populating local STT/LLM/TTS fields.
    pub fn record_delegation_latency(&self, delegation_ms: f64) {
        let round1 = |v: f64| (v * 10.0).round() / 10.0;
        let mut g = self.inner.write().unwrap();
        g.latencies.stt_ms = None;
        g.latencies.llm_first_token_ms = None;
        g.latencies.tts_first_audio_ms = None;
        g.latencies.tts_chunk_ms = None;
        g.latencies.delegation_ms = Some(round1(delegation_ms));
        g.latencies.updated_at = Some(iso_utc(None));
    }

    // --- Approvals (atomic single-resolution) ---

    pub fn create_user_input_request(
        &self,
        thread_id: impl Into<String>,
        turn_id: Option<String>,
        questions: Vec<UserInputQuestion>,
        timeout_sec: f64,
    ) -> (
        UserInputRequestRecord,
        oneshot::Receiver<HashMap<String, Vec<String>>>,
    ) {
        let rid = format!("uinp-{}", &Uuid::new_v4().simple().to_string()[..8]);
        let now = Utc::now();
        let ms = (timeout_sec.max(0.0) * 1000.0) as i64;
        let rec = UserInputRequestRecord {
            request_id: rid.clone(),
            thread_id: thread_id.into(),
            turn_id,
            questions,
            status: "pending".to_string(),
            answers: HashMap::new(),
            created_at: iso_utc(Some(now)),
            expires_at: iso_utc(Some(now + ChronoDuration::milliseconds(ms))),
            resolved_at: None,
        };
        let (tx, rx) = oneshot::channel();
        let snapshot = {
            let mut g = self.inner.write().unwrap();
            g.user_inputs.insert(rid.clone(), rec.clone());
            g.user_input_waiters.insert(rid, tx);
            // Keep at most 24 historical records
            if g.user_inputs.len() > 24 {
                let mut resolved_ids: Vec<(String, String)> = g
                    .user_inputs
                    .values()
                    .filter(|r| r.status != "pending")
                    .map(|r| (r.created_at.clone(), r.request_id.clone()))
                    .collect();
                resolved_ids.sort_by(|a, b| a.0.cmp(&b.0));
                let to_remove = g.user_inputs.len().saturating_sub(24);
                for (_, id) in resolved_ids.into_iter().take(to_remove) {
                    g.user_inputs.remove(&id);
                }
            }
            Self::sorted_user_inputs_inner(&g)
        };
        let _ = self.activity_tx.send(ActivityEvent::UserInputs(snapshot));
        (rec, rx)
    }

    pub fn resolve_user_input_request(
        &self,
        request_id: &str,
        answers: HashMap<String, Vec<String>>,
        expired: bool,
    ) -> (bool, Option<UserInputRequestRecord>, String) {
        let (ok, cloned_opt, reason, snapshot) = {
            let mut g = self.inner.write().unwrap();
            let Some(rec) = g.user_inputs.get_mut(request_id) else {
                return (false, None, "not_found".to_string());
            };
            if rec.status != "pending" {
                let status_reason = format!("already_{}", rec.status);
                return (false, Some(rec.clone()), status_reason);
            }
            rec.status = if expired {
                "expired".to_string()
            } else {
                "answered".to_string()
            };
            if !expired {
                rec.answers = answers.clone();
            }
            rec.resolved_at = Some(iso_utc(None));
            let cloned = rec.clone();
            if let Some(tx) = g.user_input_waiters.remove(request_id) {
                let _ = tx.send(if expired { HashMap::new() } else { answers });
            }
            let snap = Self::sorted_user_inputs_inner(&g);
            (true, Some(cloned), "ok".to_string(), snap)
        };
        let _ = self.activity_tx.send(ActivityEvent::UserInputs(snapshot));
        (ok, cloned_opt, reason)
    }

    /// Cancel all pending user-input requests belonging to `thread_id` (empty answers, marked expired).
    pub fn cancel_pending_user_inputs_for_thread(&self, thread_id: &str) -> usize {
        let (cancelled, snapshot) = {
            let mut g = self.inner.write().unwrap();
            let ids: Vec<String> = g
                .user_inputs
                .values()
                .filter(|r| r.status == "pending" && r.thread_id == thread_id)
                .map(|r| r.request_id.clone())
                .collect();
            if ids.is_empty() {
                return 0;
            }
            let now = iso_utc(None);
            for id in &ids {
                if let Some(rec) = g.user_inputs.get_mut(id) {
                    rec.status = "expired".to_string();
                    rec.resolved_at = Some(now.clone());
                }
                if let Some(tx) = g.user_input_waiters.remove(id) {
                    let _ = tx.send(HashMap::new());
                }
            }
            (ids.len(), Self::sorted_user_inputs_inner(&g))
        };
        let _ = self.activity_tx.send(ActivityEvent::UserInputs(snapshot));
        cancelled
    }

    pub fn create_approval(
        &self,
        action: impl Into<String>,
        initiator: impl Into<String>,
        timeout_sec: f64,
        approval_id: Option<String>,
    ) -> (ApprovalRecord, oneshot::Receiver<bool>) {
        let aid = approval_id
            .unwrap_or_else(|| format!("appr-{}", &Uuid::new_v4().simple().to_string()[..8]));
        let now = Utc::now();
        let ms = (timeout_sec.max(0.0) * 1000.0) as i64;
        let rec = ApprovalRecord {
            approval_id: aid.clone(),
            action: action.into(),
            initiator: initiator.into(),
            status: "pending".to_string(),
            created_at: iso_utc(Some(now)),
            expires_at: iso_utc(Some(now + ChronoDuration::milliseconds(ms))),
            resolved_at: None,
            resolved_by: None,
        };
        let (tx, rx) = oneshot::channel();
        let approvals_snapshot = {
            let mut g = self.inner.write().unwrap();
            g.approvals.insert(aid.clone(), rec.clone());
            g.approval_waiters.insert(aid, tx);
            Self::sorted_approvals_inner(&g)
        };
        let _ = self
            .activity_tx
            .send(ActivityEvent::Approvals(approvals_snapshot));
        (rec, rx)
    }

    pub fn resolve_approval(
        &self,
        approval_id: &str,
        approved: bool,
        resolved_by: &str,
        expired: bool,
    ) -> (bool, Option<ApprovalRecord>, String) {
        let (ok, cloned_opt, reason, approvals_snapshot) = {
            let mut g = self.inner.write().unwrap();
            let is_demo = !g.approvals.contains_key(approval_id)
                && g.demo_approvals.contains_key(approval_id);

            let rec_opt = if is_demo {
                g.demo_approvals.get_mut(approval_id)
            } else {
                g.approvals.get_mut(approval_id)
            };

            let Some(rec) = rec_opt else {
                return (false, None, "not_found".to_string());
            };
            if rec.status != "pending" {
                let status_reason = format!("already_{}", rec.status);
                return (false, Some(rec.clone()), status_reason);
            }

            rec.status = if expired {
                "expired".to_string()
            } else if approved {
                "approved".to_string()
            } else {
                "denied".to_string()
            };
            rec.resolved_at = Some(iso_utc(None));
            rec.resolved_by = Some(if expired {
                "timeout".to_string()
            } else {
                resolved_by.to_string()
            });
            let cloned = rec.clone();

            if let Some(tx) = g.approval_waiters.remove(approval_id) {
                let _ = tx.send(approved && !expired);
            }
            let snap = if is_demo {
                None
            } else {
                Some(Self::sorted_approvals_inner(&g))
            };
            (true, Some(cloned.clone()), cloned.status, snap)
        };
        if let Some(apprs) = approvals_snapshot {
            let _ = self.activity_tx.send(ActivityEvent::Approvals(apprs));
        }
        (ok, cloned_opt, reason)
    }

    pub fn get_approval(&self, approval_id: &str) -> Option<ApprovalRecord> {
        let g = self.inner.read().unwrap();
        g.approvals.get(approval_id).cloned()
    }

    pub fn get_pending_approval(&self) -> Option<ApprovalRecord> {
        let g = self.inner.read().unwrap();
        g.approvals
            .values()
            .find(|r| r.status == "pending")
            .cloned()
    }

    pub fn has_pending_approval_or_user_input(&self) -> bool {
        let g = self.inner.read().unwrap();
        g.approvals.values().any(|r| r.status == "pending")
            || g.user_inputs.values().any(|r| r.status == "pending")
    }

    // --- Tasks ---

    pub fn upsert_task(&self, mut record: BackgroundTaskRecord) {
        record.updated_at = iso_utc(None);
        record.reasoning_preview = record
            .reasoning_preview
            .map(|s| truncate_utf8_bytes(&s, 8192))
            .filter(|s| !s.is_empty());
        record.output_tail = record
            .output_tail
            .map(|s| tail_utf8_bytes(&s, 1500))
            .filter(|s| !s.is_empty());
        if record.steps.len() > MAX_TASK_STEPS {
            let drain_count = record.steps.len() - MAX_TASK_STEPS;
            record.steps.drain(0..drain_count);
        }
        for step in &mut record.steps {
            step.sanitize_bounds();
        }
        let tasks_snapshot = {
            let mut g = self.inner.write().unwrap();
            let seq = g.next_task_seq;
            g.next_task_seq = g.next_task_seq.wrapping_add(1);
            g.task_seq.insert(record.task_id.clone(), seq);
            g.tasks.insert(record.task_id.clone(), record);

            // Prune terminal tasks above 50 newest, keeping all active tasks untouched
            let mut terminal: Vec<(String, String, u64)> = g
                .tasks
                .values()
                .filter(|t| t.status != "running" && t.status != "waiting_approval")
                .map(|t| {
                    let s = g.task_seq.get(&t.task_id).copied().unwrap_or(0);
                    (t.task_id.clone(), t.updated_at.clone(), s)
                })
                .collect();
            if terminal.len() > 50 {
                terminal.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));
                for (id, _, _) in terminal.into_iter().skip(50) {
                    g.tasks.remove(&id);
                    g.task_seq.remove(&id);
                }
            }

            Self::sorted_tasks_inner(&g)
        };
        let _ = self.activity_tx.send(ActivityEvent::Tasks(tasks_snapshot));
    }

    pub fn get_task(&self, task_id: &str) -> Option<BackgroundTaskRecord> {
        self.inner.read().unwrap().tasks.get(task_id).cloned()
    }

    pub fn list_tasks(&self, include_completed: bool) -> Vec<BackgroundTaskRecord> {
        let g = self.inner.read().unwrap();
        let mut items: Vec<BackgroundTaskRecord> = g
            .tasks
            .values()
            .filter(|t| {
                include_completed || t.status == "running" || t.status == "waiting_approval"
            })
            .cloned()
            .collect();
        items.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.task_id.cmp(&a.task_id))
        });
        items
    }

    /// Boot-time hydration of persisted background tasks from SQLite.
    pub fn hydrate_tasks_from_db(&self, rows: Vec<crate::db::BackgroundTaskRow>) {
        let mut g = self.inner.write().unwrap();
        for row in rows.into_iter().take(50) {
            let rec = background_task_record_from_row(row);
            let seq = g.next_task_seq;
            g.next_task_seq = g.next_task_seq.wrapping_add(1);
            g.task_seq.insert(rec.task_id.clone(), seq);
            g.tasks.insert(rec.task_id.clone(), rec);
        }
    }

    pub fn demo_tasks_list(&self, include_completed: bool) -> Vec<BackgroundTaskRecord> {
        build_demo_tasks(Utc::now())
            .into_iter()
            .filter(|t| {
                include_completed || t.status == "running" || t.status == "waiting_approval"
            })
            .collect()
    }

    // --- T3 Watches ---

    pub fn upsert_t3_watch(&self, mut record: T3WatchRecord) {
        let now = Utc::now();
        record.updated_at = iso_utc(Some(now));
        record.reply_preview = record
            .reply_preview
            .map(|s| truncate_utf8_bytes(&s, 600))
            .filter(|s| !s.is_empty());

        let watches_snapshot = {
            let mut g = self.inner.write().unwrap();
            g.t3_watches.insert(record.watch_id.clone(), record);

            // Prune non-waiting watches: keep up to 10 most recent within 5 minutes TTL.
            let cutoff = now - ChronoDuration::seconds(300);
            let mut finished: Vec<(String, String)> = g
                .t3_watches
                .values()
                .filter(|w| w.status != "waiting")
                .filter_map(|w| {
                    let keep_ttl = DateTime::parse_from_rfc3339(&w.updated_at)
                        .map(|dt| dt.with_timezone(&Utc) >= cutoff)
                        .unwrap_or(false);
                    if keep_ttl {
                        Some((w.watch_id.clone(), w.updated_at.clone()))
                    } else {
                        None
                    }
                })
                .collect();
            finished.sort_by(|a, b| b.1.cmp(&a.1));
            let keep_ids: std::collections::HashSet<String> =
                finished.into_iter().take(10).map(|(id, _)| id).collect();
            g.t3_watches
                .retain(|id, w| w.status == "waiting" || keep_ids.contains(id));

            Self::sorted_t3_watches_inner(&g)
        };
        let _ = self
            .activity_tx
            .send(ActivityEvent::T3Watches(watches_snapshot));
    }

    pub fn list_t3_watches(&self) -> Vec<T3WatchRecord> {
        let g = self.inner.read().unwrap();
        Self::sorted_t3_watches_inner(&g)
    }

    // --- Health, Readiness & Snapshots ---

    fn overall_health_inner(g: &StateInner) -> &'static str {
        if g.services
            .values()
            .any(|s| s.status == "offline" || s.status == "degraded")
        {
            "degraded"
        } else {
            "ok"
        }
    }

    pub fn readiness_report(&self) -> serde_json::Value {
        let g = self.inner.read().unwrap();
        let core_svc = g
            .services
            .get("engram-core")
            .cloned()
            .unwrap_or_else(|| ServiceHealthItem::new("engram-core", "offline", "missing"));
        let voice_svc = g
            .services
            .get("voice-pipeline")
            .cloned()
            .unwrap_or_else(|| ServiceHealthItem::new("voice-pipeline", "degraded", "missing"));

        let core_ready = core_svc.status == "ok";
        let vad_real = g.voice.vad_backend == "silero_onnx";
        let voice_ready = voice_svc.status == "ok"
            && vad_real
            && g.voice.stt_available
            && g.voice.tts_available;
        let opencode_ready = g.opencode_connected && g.opencode_authenticated;
        let pulsar_ready = g.station.connected;
        let ready = core_ready && voice_ready && opencode_ready && pulsar_ready;

        serde_json::json!({
            "ready": ready,
            "overall": Self::overall_health_inner(&g),
            "checks": {
                "core": {
                    "ready": core_ready,
                    "status": core_svc.status,
                    "detail": core_svc.detail,
                },
                "voice": {
                    "ready": voice_ready,
                    "status": voice_svc.status,
                    "vad_backend": g.voice.vad_backend,
                    "vad_is_fallback": !vad_real,
                    "stt_engine": g.voice.stt_engine,
                    "stt_available": g.voice.stt_available,
                    "stt_detail": g.voice.stt_detail,
                    "tts_engine": g.voice.tts_engine,
                    "tts_available": g.voice.tts_available,
                    "tts_detail": g.voice.tts_detail,
                    "detail": voice_svc.detail,
                },
                "opencode": {
                    "ready": opencode_ready,
                    "connected": g.opencode_connected,
                    "authenticated": g.opencode_authenticated,
                    "status": g.opencode_status,
                },
                "pulsar": {
                    "ready": pulsar_ready,
                    "connected": g.station.connected,
                    "mode": g.station.mode,
                    "status": g.station.native_api_status,
                },
            },
            "station_connected": g.station.connected,
            "opencode_connected": g.opencode_connected,
            "opencode_authenticated": g.opencode_authenticated,
        })
    }

    pub fn is_ready(&self) -> bool {
        self.readiness_report()["ready"].as_bool().unwrap_or(false)
    }

    pub fn snapshot(
        &self,
        demo: Option<&str>,
        public_config: Option<serde_json::Value>,
        admin_auth_required: bool,
    ) -> serde_json::Value {
        let should_demo = {
            let g = self.inner.read().unwrap();
            demo == Some("degraded") || (demo.is_none() && g.demo_mode)
        };
        if should_demo {
            return self.build_demo_degraded_snapshot(public_config, admin_auth_required);
        }

        let ready = self.is_ready();
        let g = self.inner.read().unwrap();
        let fsm_duration_sec = (g.fsm_state_instant.elapsed().as_secs_f64() * 10.0).round() / 10.0;
        let uptime_sec = (g.started_at.elapsed().as_secs_f64() * 10.0).round() / 10.0;

        let approvals = Self::sorted_approvals_inner(&g);
        let user_inputs = Self::sorted_user_inputs_inner(&g);
        let tasks = Self::sorted_tasks_inner(&g);
        let t3_watches = Self::sorted_t3_watches_inner(&g);

        let services: Vec<ServiceHealthItem> = g
            .service_order
            .iter()
            .filter_map(|k| g.services.get(k).cloned())
            .collect();

        let snapshot = StatusSnapshot {
            status: Self::overall_health_inner(&g).to_string(),
            ready,
            demo_mode: false,
            admin_auth_required,
            updated_at: iso_utc(None),
            uptime_sec,
            station: g.station.clone(),
            voice: g.voice.clone(),
            dialogue: DialogueSnapshot {
                fsm_state: g.fsm_state.clone(),
                fsm_state_since: g.fsm_state_since.clone(),
                fsm_duration_sec,
                active_turn_id: g.active_turn_id.clone(),
                active_turn: g.active_turn.clone(),
                mode: g.dialogue_mode.clone(),
                turn_count: g.dialogue_turn_count,
                continuation_score: g.dialogue_continuation_score,
                follow_up_window_sec: g.dialogue_follow_up_window_sec,
                last_close_reason: g.dialogue_last_close_reason.clone(),
                voice_thread_id: None,
                thread_turns: 0,
                thread_effective_tokens: 0,
                thread_idle_sec: None,
                pending_memory_turns: 0,
                consolidating: false,
                last_consolidated_at_ms: None,
                latencies: g.latencies.clone(),
                transcript: g.transcript.iter().cloned().collect(),
            },
            approvals,
            user_inputs,
            media: g.media.clone(),
            opencode: OpenCodeSnapshot {
                transport: g.opencode_transport.clone(),
                connected: g.opencode_connected,
                authenticated: g.opencode_authenticated,
                opencode_api_key_set: g.opencode_api_key_set,
                alibaba_api_key_set: g.alibaba_api_key_set,
                workspace_id: g.opencode_workspace_id.clone(),
                status: g.opencode_status.clone(),
                account_info: g.opencode_account_info.clone(),
                account: g.opencode_account_info.clone(),
                provider: public_config
                    .as_ref()
                    .and_then(|c| c.pointer("/opencode/provider").and_then(|v| v.as_str()))
                    .map(str::to_string)
                    .unwrap_or_else(|| g.opencode_provider.clone()),
                working_model: public_config
                    .as_ref()
                    .and_then(|c| c.pointer("/opencode/working_model").and_then(|v| v.as_str()))
                    .map(str::to_string)
                    .unwrap_or_else(|| g.opencode_working_model.clone()),
                realtime_model: public_config
                    .as_ref()
                    .and_then(|c| c.pointer("/voice/realtime_model").and_then(|v| v.as_str()))
                    .map(str::to_string)
                    .unwrap_or_else(|| g.opencode_realtime_model.clone()),
                reasoning_effort: public_config
                    .as_ref()
                    .and_then(|c| {
                        c.pointer("/opencode/interactive_effort")
                            .and_then(|v| v.as_str())
                    })
                    .map(str::to_string)
                    .unwrap_or_else(|| g.opencode_reasoning_effort.clone()),
                tool_choice: public_config
                    .as_ref()
                    .and_then(|c| c.pointer("/opencode/tool_choice").and_then(|v| v.as_str()))
                    .map(str::to_string)
                    .unwrap_or_else(|| g.opencode_tool_choice.clone()),
                tasks,
            },
            t3_watches,
            services,
            config: public_config.unwrap_or_else(|| serde_json::json!({})),
        };
        serde_json::to_value(snapshot).unwrap_or_else(|_| serde_json::json!({}))
    }

    fn build_demo_degraded_snapshot(
        &self,
        public_config: Option<serde_json::Value>,
        admin_auth_required: bool,
    ) -> serde_json::Value {
        let now = Utc::now();
        let (uptime_sec, opencode_transport, opencode_account_info, demo_approvals) = {
            let mut g = self.inner.write().unwrap();
            Self::init_demo_approvals(&mut g);
            if let Some(pending) = g.demo_approvals.get_mut("demo-appr-1") {
                if pending.status == "pending" {
                    if let Ok(exp) = DateTime::parse_from_rfc3339(&pending.expires_at) {
                        if exp.with_timezone(&Utc) <= now + ChronoDuration::seconds(5) {
                            pending.expires_at = iso_utc(Some(now + ChronoDuration::seconds(90)));
                        }
                    }
                }
            }
            let uptime = (g.started_at.elapsed().as_secs_f64() * 10.0).round() / 10.0;
            let mut apprs: Vec<ApprovalRecord> = g.demo_approvals.values().cloned().collect();
            apprs.sort_by(|a, b| a.approval_id.cmp(&b.approval_id));
            (
                uptime,
                g.opencode_transport.clone(),
                g.opencode_account_info.clone(),
                apprs,
            )
        };

        let now_ms = now.timestamp_millis().max(0) as u64;
        let long_transcript: Vec<TranscriptEntry> = vec![
            TranscriptEntry {
                id: "demo-0".into(),
                role: "user".into(),
                text: "Доброе утро! Поставь спокойный джаз и приглуши подсветку до 75%.".into(),
                timestamp: iso_utc(Some(now - ChronoDuration::minutes(8))),
                latency_ms: None,
                turn_id: None,
                kind: TranscriptKind::Message,
                reasoning_summary: None,
                thinking: Vec::new(),
                task_ref: None,
                choices: None,
            },
            TranscriptEntry {
                id: "demo-1".into(),
                role: "assistant".into(),
                text: "Готово — включил утренний джаз на Станции и снизил яркость подсветки до 75%.".into(),
                timestamp: iso_utc(Some(now - ChronoDuration::minutes(8) + ChronoDuration::seconds(3))),
                latency_ms: Some(1650.0),
                turn_id: Some("demo-turn-1".into()),
                kind: TranscriptKind::Message,
                reasoning_summary: None,
                thinking: vec![
                    ThinkingStep {
                        id: "demo-s1".into(),
                        kind: ThinkingStepKind::Tool,
                        label: "MCP: engram-media.play_music (утренний джаз)".into(),
                        detail: None,
                        args_json: None,
                        result_preview: None,
                        command: None,
                        exit_code: None,
                        error: None,
                        status: ThinkingStepStatus::Completed,
                        started_at: now_ms.saturating_sub(480_000),
                        finished_at: Some(now_ms.saturating_sub(479_680)),
                        duration_ms: Some(320),
                    },
                    ThinkingStep {
                        id: "demo-s2".into(),
                        kind: ThinkingStepKind::Tool,
                        label: "LED: яркость → 75%".into(),
                        detail: None,
                        args_json: None,
                        result_preview: None,
                        command: None,
                        exit_code: None,
                        error: None,
                        status: ThinkingStepStatus::Completed,
                        started_at: now_ms.saturating_sub(479_680),
                        finished_at: Some(now_ms.saturating_sub(479_635)),
                        duration_ms: Some(45),
                    },
                ],
                task_ref: None,
                choices: None,
            },
            TranscriptEntry {
                id: "demo-2".into(),
                role: "user".into(),
                text: "Напомни, какой фильтр мы ставили на бас, чтобы в углу не гудело?".into(),
                timestamp: iso_utc(Some(now - ChronoDuration::minutes(5))),
                latency_ms: None,
                turn_id: None,
                kind: TranscriptKind::Message,
                reasoning_summary: None,
                thinking: Vec::new(),
                task_ref: None,
                choices: None,
            },
            TranscriptEntry {
                id: "demo-3".into(),
                role: "assistant".into(),
                text: "Мы ослабили пик на 60 Гц на 4.5 дБ в профиле CamillaDSP — после этого контрабас перестал гудеть.".into(),
                timestamp: iso_utc(Some(now - ChronoDuration::minutes(5) + ChronoDuration::seconds(2))),
                latency_ms: Some(1420.0),
                turn_id: Some("demo-turn-2".into()),
                kind: TranscriptKind::Message,
                reasoning_summary: None,
                thinking: vec![
                    ThinkingStep {
                        id: "demo-s3".into(),
                        kind: ThinkingStepKind::Tool,
                        label: "MCP: engram-memory.search (\"фильтр 60 Гц бас\")".into(),
                        detail: None,
                        args_json: None,
                        result_preview: None,
                        command: None,
                        exit_code: None,
                        error: None,
                        status: ThinkingStepStatus::Completed,
                        started_at: now_ms.saturating_sub(300_000),
                        finished_at: Some(now_ms.saturating_sub(299_810)),
                        duration_ms: Some(190),
                    },
                ],
                task_ref: None,
                choices: None,
            },
            TranscriptEntry {
                id: "demo-4".into(),
                role: "user".into(),
                text: "Проверь, как идут фоновые задачи и почему подвис медиа-мост.".into(),
                timestamp: iso_utc(Some(now - ChronoDuration::minutes(1))),
                latency_ms: None,
                turn_id: None,
                kind: TranscriptKind::Message,
                reasoning_summary: None,
                thinking: Vec::new(),
                task_ref: None,
                choices: None,
            },
            TranscriptEntry {
                id: "demo-5".into(),
                role: "assistant".into(),
                text: "Сборка ARM64 идёт в фоне (шаг 2/4, проверяет зависимости ONNX Runtime). Медиа-мост перестал отвечать на healthcheck — я подготовил перезапуск контейнера, нажми «Подтвердить», чтобы перезапустить его.".into(),
                timestamp: iso_utc(Some(now - ChronoDuration::seconds(55))),
                latency_ms: Some(2410.0),
                turn_id: Some("demo-turn-3".into()),
                kind: TranscriptKind::Message,
                reasoning_summary: Some(
                    "Анализ логов ARM64 идёт штатно (шаг 2/4), а browser-audio-bridge не отвечает на /healthz. Подготовил перезапуск контейнера и отправил запрос на подтверждение.".into(),
                ),
                thinking: vec![
                    ThinkingStep {
                        id: "demo-s4".into(),
                        kind: ThinkingStepKind::Tool,
                        label: "MCP: engram-tasks.list_tasks".into(),
                        detail: None,
                        args_json: None,
                        result_preview: None,
                        command: None,
                        exit_code: None,
                        error: None,
                        status: ThinkingStepStatus::Completed,
                        started_at: now_ms.saturating_sub(58_000),
                        finished_at: Some(now_ms.saturating_sub(57_860)),
                        duration_ms: Some(140),
                    },
                    ThinkingStep {
                        id: "demo-s5".into(),
                        kind: ThinkingStepKind::Command,
                        label: "Команда: docker ps --filter name=browser-audio-bridge".into(),
                        detail: None,
                        args_json: None,
                        result_preview: None,
                        command: Some("docker ps --filter name=browser-audio-bridge".into()),
                        exit_code: Some(0),
                        error: None,
                        status: ThinkingStepStatus::Completed,
                        started_at: now_ms.saturating_sub(57_860),
                        finished_at: Some(now_ms.saturating_sub(57_580)),
                        duration_ms: Some(280),
                    },
                    ThinkingStep {
                        id: "demo-s6".into(),
                        kind: ThinkingStepKind::Command,
                        label: "Команда: curl -sf http://127.0.0.1:18098/healthz".into(),
                        detail: None,
                        args_json: None,
                        result_preview: None,
                        command: Some("curl -sf http://127.0.0.1:18098/healthz".into()),
                        exit_code: Some(7),
                        error: Some("Failed to connect to 127.0.0.1 port 18098: Connection refused".into()),
                        status: ThinkingStepStatus::Failed,
                        started_at: now_ms.saturating_sub(57_580),
                        finished_at: Some(now_ms.saturating_sub(57_485)),
                        duration_ms: Some(95),
                    },
                    ThinkingStep {
                        id: "demo-s7".into(),
                        kind: ThinkingStepKind::Approval,
                        label: "Запрос подтверждения: перезапуск browser-audio-bridge".into(),
                        detail: None,
                        args_json: None,
                        result_preview: None,
                        command: None,
                        exit_code: None,
                        error: None,
                        status: ThinkingStepStatus::Completed,
                        started_at: now_ms.saturating_sub(57_485),
                        finished_at: Some(now_ms.saturating_sub(57_425)),
                        duration_ms: Some(60),
                    },
                ],
                task_ref: None,
                choices: None,
            },
        ];

        let demo_tasks = build_demo_tasks(now);

        let demo_services = vec![
            ServiceHealthItem::new("engram-core", "ok", "HTTP and FSM active (demo degraded mode)"),
            ServiceHealthItem::new("pulsar", "offline", "Disconnected: STATION_IP unreachable (simulated)"),
            ServiceHealthItem::new("opencode-server", "degraded", "Waiting for pending user approval"),
            ServiceHealthItem::new("voice-pipeline", "ok", "Silero VAD + GigaAM ONNX + Supertonic 3 TTS"),
            ServiceHealthItem::new("music-assistant", "offline", "Bridge unreachable (simulated)"),
            ServiceHealthItem::new("browser-audio-bridge", "offline", "Stream stopped (simulated)"),
        ];

        let account_str = if opencode_account_info.is_empty() {
            "Demo · qwen3.8-omni-flash".to_string()
        } else {
            opencode_account_info
        };

        let snapshot = StatusSnapshot {
            status: "degraded".into(),
            ready: false,
            demo_mode: true,
            admin_auth_required,
            updated_at: iso_utc(Some(now)),
            uptime_sec,
            station: StationState {
                connected: false,
                mode: "mock".into(),
                heartbeat_at: Some(iso_utc(Some(now - ChronoDuration::seconds(42)))),
                native_api_status: "reconnecting".into(),
                last_error: Some("Pulsar TCP timeout (demo degraded state)".into()),
                vqe_status: "yandexmidi (offline)".into(),
                spotter_status: "alisa (offline)".into(),
                announce_status: "unavailable".into(),
                sendspin_status: "disconnected".into(),
                mic_muted: true,
                led_state: "red_muted".into(),
                last_button_event: Some("hardware_mic_mute_on".into()),
                entity_count: 23,
                voice_feature_flags: 61,
                led_panel: Self::build_demo_led_panel(),
            },
            voice: VoiceSubsystemState {
                vad_backend: "silero_onnx".into(),
                stt_engine: "gigaam_onnx:v2_rnnt".into(),
                stt_available: true,
                stt_detail: "loaded (demo)".into(),
                tts_engine: "supertonic:F1".into(),
                tts_available: true,
                tts_detail: "loaded (demo)".into(),
                realtime_configured: true,
                ..VoiceSubsystemState::default()
            },
            dialogue: DialogueSnapshot {
                fsm_state: "AWAITING_APPROVAL".into(),
                fsm_state_since: iso_utc(Some(now - ChronoDuration::seconds(8))),
                fsm_duration_sec: 8.0,
                active_turn_id: Some("turn_demo_42".into()),
                active_turn: None,
                mode: "continuous".into(),
                turn_count: 2,
                continuation_score: 0.92,
                follow_up_window_sec: 8.5,
                last_close_reason: None,
                voice_thread_id: Some("demo-thread-1".into()),
                thread_turns: 3,
                thread_effective_tokens: 4200,
                thread_idle_sec: Some(55.0),
                pending_memory_turns: 2,
                consolidating: false,
                last_consolidated_at_ms: Some((now - ChronoDuration::minutes(12)).timestamp_millis()),
                latencies: LatencyMetrics {
                    stt_ms: Some(385.0),
                    llm_first_token_ms: Some(940.0),
                    tts_first_audio_ms: Some(260.0),
                    tts_chunk_ms: Some(260.0),
                    total_ms: Some(2285.0),
                    delegation_ms: None,
                    updated_at: Some(iso_utc(Some(now - ChronoDuration::seconds(15)))),
                },
                transcript: long_transcript,
            },
            approvals: demo_approvals,
            user_inputs: Vec::new(),
            media: MediaSubsystemState {
                music_assistant_connected: false,
                music_assistant_status: "offline".into(),
                source: "sendspin".into(),
                playback_state: "paused".into(),
                track_title: "No active stream".into(),
                artist: String::new(),
                volume: Some(30),
                ducking_active: true,
                browser_bridge_connected: false,
                browser_bridge_status: "offline".into(),
                browser_active_url: String::new(),
                browser_streaming: false,
                browser_audio_active: None,
                playback_mode: MediaPlaybackMode::Link.as_str().into(),
                browser_music_service: BrowserMusicService::YoutubeMusic.as_str().into(),
                browser_music_service_url: BrowserMusicService::YoutubeMusic
                    .service_url()
                    .map(str::to_string),
            },
            opencode: OpenCodeSnapshot {
                transport: opencode_transport,
                connected: true,
                authenticated: true,
                opencode_api_key_set: true,
                alibaba_api_key_set: true,
                workspace_id: "demo-workspace".to_string(),
                status: "waiting_approval".into(),
                account_info: account_str.clone(),
                account: account_str,
                provider: crate::config::DEFAULT_OPENCODE_PROVIDER.to_string(),
                working_model: crate::config::DEFAULT_OPENCODE_WORKING_MODEL.to_string(),
                realtime_model: crate::config::DEFAULT_REALTIME_MODEL.to_string(),
                reasoning_effort: "low".to_string(),
                tool_choice: "auto".to_string(),
                tasks: demo_tasks,
            },
            t3_watches: Vec::new(),
            services: demo_services,
            config: public_config.unwrap_or_else(|| serde_json::json!({})),
        };
        serde_json::to_value(snapshot).unwrap_or_else(|_| serde_json::json!({}))
    }
}

pub fn background_task_record_from_row(row: crate::db::BackgroundTaskRow) -> BackgroundTaskRecord {
    let mut steps: Vec<ThinkingStep> = row
        .steps_json
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    if steps.len() > MAX_TASK_STEPS {
        let drain_count = steps.len() - MAX_TASK_STEPS;
        steps.drain(0..drain_count);
    }
    let created_at = iso_utc(DateTime::from_timestamp_millis(row.created_at_ms));
    let updated_at = iso_utc(DateTime::from_timestamp_millis(row.updated_at_ms));
    let is_terminal = matches!(
        row.status.as_str(),
        "completed" | "failed" | "cancelled" | "interrupted"
    );
    let elapsed_sec = is_terminal.then(|| ((row.updated_at_ms - row.created_at_ms).max(0) / 1000) as u64);
    BackgroundTaskRecord {
        task_id: row.task_id.clone(),
        title: row.title.unwrap_or_else(|| row.task_id.clone()),
        status: row.status,
        kind: if row.kind.trim().is_empty() {
            TASK_KIND_BACKGROUND.to_string()
        } else {
            row.kind
        },
        summary: row.summary.unwrap_or_default(),
        progress: row.progress.unwrap_or_default(),
        created_at,
        updated_at,
        error: row.error,
        current_step: None,
        reasoning_preview: None,
        steps,
        output_tail: row.output_tail,
        approval_id: None,
        elapsed_sec,
    }
}

fn build_demo_tasks(now: DateTime<Utc>) -> Vec<BackgroundTaskRecord> {
    let now_ms = now.timestamp_millis().max(0) as u64;
    vec![
        BackgroundTaskRecord {
            task_id: "worker_a1b2c3".into(),
            title: "Анализ логов сборки ARM64".into(),
            status: "running".into(),
            kind: TASK_KIND_BACKGROUND.into(),
            summary: "Проверяет зависимости ONNX Runtime".into(),
            progress: "Шаг 2/4".into(),
            created_at: iso_utc(Some(now - ChronoDuration::minutes(3))),
            updated_at: iso_utc(Some(now - ChronoDuration::seconds(12))),
            error: None,
            current_step: Some("Команда: ldd ./target/aarch64-unknown-linux-gnu/release/engram-core".into()),
            reasoning_preview: Some("Проверяю совместимость ONNX Runtime для aarch64...".into()),
            steps: vec![
                ThinkingStep {
                    id: "demo-task-s1".into(),
                    kind: ThinkingStepKind::Command,
                    label: "shell".into(),
                    detail: Some("uname -m && cargo --version".into()),
                    args_json: Some("{\"command\":\"uname -m && cargo --version\"}".into()),
                    result_preview: Some("aarch64\ncargo 1.85.0".into()),
                    command: Some("uname -m && cargo --version".into()),
                    exit_code: Some(0),
                    error: None,
                    status: ThinkingStepStatus::Completed,
                    started_at: now_ms.saturating_sub(170_000),
                    finished_at: Some(now_ms.saturating_sub(169_820)),
                    duration_ms: Some(180),
                },
                ThinkingStep {
                    id: "demo-task-s2".into(),
                    kind: ThinkingStepKind::Command,
                    label: "shell".into(),
                    detail: Some("ldd ./target/aarch64-unknown-linux-gnu/release/engram-core".into()),
                    args_json: Some("{\"command\":\"ldd ./target/aarch64-unknown-linux-gnu/release/engram-core\"}".into()),
                    result_preview: None,
                    command: Some("ldd ./target/aarch64-unknown-linux-gnu/release/engram-core".into()),
                    exit_code: None,
                    error: None,
                    status: ThinkingStepStatus::Running,
                    started_at: now_ms.saturating_sub(12_000),
                    finished_at: None,
                    duration_ms: None,
                },
            ],
            output_tail: None,
            approval_id: None,
            elapsed_sec: Some(180),
        },
        BackgroundTaskRecord {
            task_id: "worker_d4e5f6".into(),
            title: "Перезапуск медиа-моста".into(),
            status: "waiting_approval".into(),
            kind: TASK_KIND_BACKGROUND.into(),
            summary: "Ожидает подтверждения пользователя".into(),
            progress: "Ожидание подтверждения".into(),
            created_at: iso_utc(Some(now - ChronoDuration::minutes(1))),
            updated_at: iso_utc(Some(now - ChronoDuration::seconds(4))),
            error: None,
            current_step: Some("Ожидает подтверждения".into()),
            reasoning_preview: None,
            steps: Vec::new(),
            output_tail: None,
            approval_id: Some("demo-appr-1".into()),
            elapsed_sec: Some(60),
        },
        BackgroundTaskRecord {
            task_id: "worker_g7h8i9".into(),
            title: "Проверка расписания на завтра".into(),
            status: "completed".into(),
            kind: TASK_KIND_BACKGROUND.into(),
            summary: "Собрано 3 события календаря".into(),
            progress: "Готово".into(),
            created_at: iso_utc(Some(now - ChronoDuration::minutes(9))),
            updated_at: iso_utc(Some(now - ChronoDuration::minutes(7))),
            error: None,
            current_step: None,
            reasoning_preview: None,
            steps: Vec::new(),
            output_tail: None,
            approval_id: None,
            elapsed_sec: Some(120),
        },
        BackgroundTaskRecord {
            task_id: "worker_j0k1l2".into(),
            title: "Загрузка веб-страницы с аудио".into(),
            status: "failed".into(),
            kind: TASK_KIND_BACKGROUND.into(),
            summary: "Browser Audio Bridge недоступен".into(),
            progress: "Ошибка подключения".into(),
            created_at: iso_utc(Some(now - ChronoDuration::minutes(12))),
            updated_at: iso_utc(Some(now - ChronoDuration::minutes(11))),
            error: Some("Connection refused".into()),
            current_step: None,
            reasoning_preview: None,
            steps: vec![ThinkingStep {
                id: "demo-task-s3".into(),
                kind: ThinkingStepKind::Command,
                label: "shell".into(),
                detail: Some("curl -sf http://127.0.0.1:18098/healthz".into()),
                args_json: Some("{\"command\":\"curl -sf http://127.0.0.1:18098/healthz\"}".into()),
                result_preview: None,
                command: Some("curl -sf http://127.0.0.1:18098/healthz".into()),
                exit_code: Some(7),
                error: Some("curl: (7) Failed to connect to 127.0.0.1 port 18098: Connection refused".into()),
                status: ThinkingStepStatus::Failed,
                started_at: now_ms.saturating_sub(700_000),
                finished_at: Some(now_ms.saturating_sub(699_910)),
                duration_ms: Some(90),
            }],
            output_tail: None,
            approval_id: None,
            elapsed_sec: Some(60),
        },
        BackgroundTaskRecord {
            task_id: "worker_m3n4o5".into(),
            title: "Поиск подкаста".into(),
            status: "cancelled".into(),
            kind: TASK_KIND_BACKGROUND.into(),
            summary: "Отменено голосовой командой".into(),
            progress: "Отменено".into(),
            created_at: iso_utc(Some(now - ChronoDuration::minutes(15))),
            updated_at: iso_utc(Some(now - ChronoDuration::minutes(14))),
            error: None,
            current_step: None,
            reasoning_preview: None,
            steps: Vec::new(),
            output_tail: None,
            approval_id: None,
            elapsed_sec: Some(60),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_led_panel_seq_broadcast_offline_and_demo() {
        let store = StateStore::new(false);
        let mut rx = store.subscribe_led();

        let initial = store.led_panel_snapshot(None);
        assert_eq!(initial.seq, 1);
        assert_eq!(initial.source, "offline");
        assert!(!initial.synced);

        // Unrelated StationState edit must not increment seq or broadcast
        store.update_station(|st| {
            st.entity_count = 23;
            st.heartbeat_at = Some("2026-12-02T12:00:00Z".into());
        });
        assert!(rx.try_recv().is_err());
        assert_eq!(store.led_panel_snapshot(None).seq, 1);

        // LED/voice/mic change increments seq and broadcasts
        store.update_station(|st| {
            st.led_panel.synced = true;
            st.led_panel.source = "live".into();
            st.led_panel.effect = "Plasma".into();
            st.led_panel.brightness = 0.8;
            st.led_state = "listening".into();
            st.mic_muted = true;
        });
        let ev = rx.try_recv().expect("expected LED broadcast");
        assert_eq!(ev.seq, 2);
        assert_eq!(ev.effect, "Plasma");
        assert_eq!(ev.voice_state, "listening");
        assert!(ev.mic_muted);

        // Offline preserves last confirmed values while setting synced=false
        store.update_station(|st| {
            st.led_panel.synced = false;
            st.led_panel.source = "offline".into();
        });
        let off = rx.try_recv().expect("expected offline broadcast");
        assert_eq!(off.seq, 3);
        assert!(!off.synced);
        assert_eq!(off.source, "offline");
        assert_eq!(off.effect, "Plasma");
        assert!((off.brightness - 0.8).abs() < 1e-6);

        // Deterministic demo snapshot
        let demo = store.led_panel_snapshot(Some("degraded"));
        assert_eq!(demo.source, "demo");
        assert!(!demo.synced);
        assert_eq!(demo.effect, "Plasma");
        assert_eq!(demo.voice_state, "red_muted");
        assert!(demo.mic_muted);
        assert!(!demo.engine_available);
        assert!(demo.engine_error.is_none());

        // Engine metadata updates bump seq and stay lean (no source code in status snapshot)
        store.update_station(|st| {
            st.led_panel.engine_available = true;
            st.led_panel.engine_error = Some("frame timeout".to_string());
        });
        let eng = rx.try_recv().expect("expected engine metadata broadcast");
        assert!(eng.engine_available);
        assert_eq!(eng.engine_error.as_deref(), Some("frame timeout"));
        let status_json = store.snapshot(None, None, false);
        assert_eq!(status_json["station"]["led_panel"]["engine_available"], true);
        assert_eq!(
            status_json["station"]["led_panel"]["engine_error"],
            "frame timeout"
        );
        assert!(status_json["station"]["led_panel"].get("effects").is_none());
    }

    #[test]
    fn test_utf8_truncation_and_backward_compat_serde() {
        let cyrillic = "Привет, мир! Проверка границ UTF-8 символов.";
        let head = truncate_utf8_bytes(cyrillic, 13);
        assert!(head.len() <= 13);
        assert!(std::str::from_utf8(head.as_bytes()).is_ok());

        let tail = tail_utf8_bytes(cyrillic, 15);
        assert!(tail.len() <= 15);
        assert!(std::str::from_utf8(tail.as_bytes()).is_ok());

        // Legacy TranscriptEntry JSON without new fields
        let legacy_entry_json = r#"{"id":"e1","role":"user","text":"Привет","timestamp":"2026-12-03T00:00:00Z","latency_ms":null}"#;
        let entry: TranscriptEntry = serde_json::from_str(legacy_entry_json).unwrap();
        assert_eq!(entry.kind, TranscriptKind::Message);
        assert!(entry.thinking.is_empty());
        assert!(entry.turn_id.is_none());
        assert!(entry.task_ref.is_none());

        // Legacy BackgroundTaskRecord JSON without new fields
        let legacy_task_json = r#"{"task_id":"w1","title":"Test","status":"running","summary":"","progress":"","created_at":"2026-12-03T00:00:00Z","updated_at":"2026-12-03T00:00:00Z","error":null}"#;
        let task: BackgroundTaskRecord = serde_json::from_str(legacy_task_json).unwrap();
        assert_eq!(task.kind, TASK_KIND_BACKGROUND);
        assert!(task.current_step.is_none());
        assert!(task.steps.is_empty());
        assert!(task.approval_id.is_none());
    }

    #[test]
    fn test_transcript_cap_and_thinking_steps_invariant() {
        let store = StateStore::new(false);
        for i in 0..MAX_TRANSCRIPT_ENTRIES {
            store.add_transcript("user", format!("msg-{i}"), None);
        }
        // Adding assistant message with 5 thinking steps evicts only 1 oldest entry, keeping cap total
        let steps: Vec<ThinkingStep> = (0..5)
            .map(|i| ThinkingStep {
                id: format!("s-{i}"),
                kind: ThinkingStepKind::Tool,
                label: format!("tool_{i}"),
                detail: None,
                args_json: None,
                result_preview: None,
                command: None,
                exit_code: None,
                error: None,
                status: ThinkingStepStatus::Completed,
                started_at: 1000 + i,
                finished_at: Some(1010 + i),
                duration_ms: Some(10),
            })
            .collect();
        store.add_assistant_transcript(
            "Финальный ответ",
            Some(123.4),
            Some("turn-1".into()),
            Some("Краткое рассуждение".into()),
            steps,
        );

        let snap = store.snapshot(None, None, false);
        let transcript = snap["dialogue"]["transcript"].as_array().unwrap();
        assert_eq!(transcript.len(), MAX_TRANSCRIPT_ENTRIES);
        assert_eq!(transcript[0]["text"], "msg-1");
        let last = &transcript[MAX_TRANSCRIPT_ENTRIES - 1];
        assert_eq!(last["role"], "assistant");
        assert_eq!(last["thinking"].as_array().unwrap().len(), 5);
        assert_eq!(last["reasoning_summary"], "Краткое рассуждение");
    }

    #[test]
    fn test_hydrate_cross_thread_dividers_and_dedup() {
        use crate::db::{MessageRow, MessageWithToolCalls};

        let make_row = |seq: i64, thread_id: &str, role: &str, content: &str| MessageWithToolCalls {
            message: MessageRow {
                seq,
                id: format!("msg_{seq}"),
                thread_id: thread_id.to_string(),
                turn_id: None,
                role: role.to_string(),
                kind: Some("chat".to_string()),
                channel: Some("web_text".to_string()),
                content: content.to_string(),
                reasoning_summary: None,
                choices_json: None,
                task_ref_json: None,
                interrupted: false,
                latency_json: None,
                created_at_ms: 1_700_000_000_000 + seq * 1000,
                consolidate_eligible: true,
                consolidated_at_ms: None,
                consolidation_attempts: 0,
                consolidation_error: None,
            },
            tool_calls: Vec::new(),
        };

        let store = StateStore::new(false);
        // Empty transcript must never receive a leading divider
        assert!(store.add_thread_divider(Some("thr_empty"), Some(1_700_000_000_000)).is_none());

        let rows = vec![
            make_row(1, "thr_old1", "user", "Привет из треда 1"),
            make_row(2, "thr_old1", "assistant", "Ответ из треда 1"),
            make_row(3, "thr_old2", "user", "Вопрос в треде 2"),
            make_row(4, "thr_old2", "assistant", "Ответ в треде 2"),
        ];
        // Active thread thr_active has 0 messages right after thr_old2
        store.hydrate_transcript_from_db(rows, Some(("thr_active", 1_700_000_010_000)));

        let snap = store.snapshot(None, None, false);
        let items = snap["dialogue"]["transcript"].as_array().unwrap();
        let kinds: Vec<&str> = items.iter().map(|e| e["kind"].as_str().unwrap()).collect();
        let ids: Vec<&str> = items.iter().map(|e| e["id"].as_str().unwrap()).collect();
        assert_eq!(
            kinds,
            vec![
                "message",
                "message",
                "thread_divider",
                "message",
                "message",
                "thread_divider",
            ]
        );
        assert_eq!(
            ids,
            vec![
                "msg_1",
                "msg_2",
                "divider-thr_old2",
                "msg_3",
                "msg_4",
                "divider-thr_active",
            ]
        );
        assert_eq!(items[2]["text"], THREAD_DIVIDER_LABEL);
        assert_eq!(items[5]["text"], THREAD_DIVIDER_LABEL);

        // Repeated rotation on an already-empty thread updates the trailing divider without duplicating
        assert!(
            store
                .add_thread_divider(Some("thr_active_2"), Some(1_700_000_020_000))
                .is_none()
        );
        let snap2 = store.snapshot(None, None, false);
        let items2 = snap2["dialogue"]["transcript"].as_array().unwrap();
        assert_eq!(items2.len(), 6);
        assert_eq!(items2[5]["id"], "divider-thr_active_2");
        assert_eq!(items2[5]["kind"], "thread_divider");
    }

    #[test]
    fn test_t3_watches_pruning_keeps_waiting_and_caps_finished() {
        let store = StateStore::new(false);
        let now = Utc::now();
        for i in 0..14 {
            store.upsert_t3_watch(T3WatchRecord {
                watch_id: format!("t3w-done-{i}"),
                thread_id: format!("thread-{i}"),
                subject: format!("Subj {i}"),
                status: "replied".into(),
                created_at: iso_utc(Some(now)),
                updated_at: iso_utc(Some(now)),
                expires_at: iso_utc(Some(now + ChronoDuration::minutes(10))),
                reply_preview: Some("ok".into()),
            });
        }
        store.upsert_t3_watch(T3WatchRecord {
            watch_id: "t3w-wait-1".into(),
            thread_id: "thread-wait".into(),
            subject: "Waiting".into(),
            status: "waiting".into(),
            created_at: iso_utc(Some(now)),
            updated_at: iso_utc(Some(now)),
            expires_at: iso_utc(Some(now + ChronoDuration::minutes(10))),
            reply_preview: None,
        });
        let watches = store.list_t3_watches();
        assert_eq!(watches.iter().filter(|w| w.status == "waiting").count(), 1);
        assert_eq!(watches.iter().filter(|w| w.status == "replied").count(), 10);
    }

    #[test]
    fn test_terminal_tasks_pruned_to_50_keeping_active() {
        let store = StateStore::new(false);
        let make_task = |id: &str, status: &str| BackgroundTaskRecord {
            task_id: id.to_string(),
            title: id.to_string(),
            status: status.to_string(),
            kind: TASK_KIND_BACKGROUND.to_string(),
            summary: String::new(),
            progress: String::new(),
            created_at: iso_utc(None),
            updated_at: iso_utc(None),
            error: None,
            current_step: None,
            reasoning_preview: None,
            steps: Vec::new(),
            output_tail: None,
            approval_id: None,
            elapsed_sec: None,
        };

        store.upsert_task(make_task("active-run", "running"));
        store.upsert_task(make_task("active-appr", "waiting_approval"));
        for i in 0..60 {
            store.upsert_task(make_task(&format!("done-{i}"), "completed"));
        }

        let all = store.list_tasks(true);
        assert_eq!(all.len(), 52);
        assert!(store.get_task("active-run").is_some());
        assert!(store.get_task("active-appr").is_some());
        assert!(store.get_task("done-0").is_none());
        assert!(store.get_task("done-9").is_none());
        assert!(store.get_task("done-10").is_some());
        assert!(store.get_task("done-59").is_some());
    }

    #[test]
    fn test_active_turn_partial_reply_8192_utf8_cap_and_step_helpers() {
        let store = StateStore::new(false);
        store.ensure_active_turn("rt-turn-1", "thinking");
        store.upsert_active_turn_step(
            "step-ws-1",
            ThinkingStepKind::Tool,
            "Поиск в сети",
            Some("«погода в Москве»".into()),
            Some("calling_tool"),
        );
        store.complete_active_turn_step(
            Some("step-ws-1"),
            Some(ThinkingStepKind::Tool),
            Some("Поиск в сети"),
            Some("«погода в Москве»".into()),
            false,
            Some("thinking"),
        );

        // Append > 8192 bytes of multibyte UTF-8 text ("я" = 2 bytes in UTF-8)
        let chunk = "я".repeat(5000); // 10,000 bytes
        store.append_active_turn_partial_reply(&chunk, "rt-turn-1");

        let snap = store.active_turn_snapshot().expect("active turn");
        assert_eq!(snap.turn_id, "rt-turn-1");
        assert_eq!(snap.phase, "responding");
        assert_eq!(snap.steps.len(), 1);
        assert_eq!(snap.steps[0].status, ThinkingStepStatus::Completed);
        assert!(snap.steps[0].duration_ms.is_some());
        assert!(snap.partial_reply.len() <= 8192);
        assert!(snap.partial_reply.len() > 4096);
        assert!(std::str::from_utf8(snap.partial_reply.as_bytes()).is_ok());
    }

    #[test]
    fn test_is_announce_or_ducking_active_covers_fsm_and_led_states() {
        let store = StateStore::new(false);
        assert!(!store.is_announce_or_ducking_active());

        // Active FSM states suppress 2->3 even with announce_status=="idle" and ducking_active==false
        for st in ["LISTENING", "THINKING", "SPEAKING", "FOLLOW_UP", "AWAITING_APPROVAL"] {
            store.set_fsm_state(st, None);
            assert!(
                store.is_announce_or_ducking_active(),
                "expected active for FSM state {st}"
            );
        }
        store.set_fsm_state("IDLE", None);
        assert!(!store.is_announce_or_ducking_active());

        // Active voice LED state also returns true, whereas red_muted/unknown does not
        for led in ["listening", "thinking", "speaking"] {
            store.update_station(|st| st.led_state = led.to_string());
            assert!(store.is_announce_or_ducking_active());
        }
        store.update_station(|st| st.led_state = "red_muted".to_string());
        assert!(!store.is_announce_or_ducking_active());
        store.update_station(|st| st.led_state = "idle".to_string());
        assert!(!store.is_announce_or_ducking_active());

        // Atomic finish_announce_if_idle guards against on_voice_start race (led_state == "listening" while fsm_state == "IDLE")
        store.update_station(|st| {
            st.announce_status = "playing".to_string();
            st.led_state = "listening".to_string();
        });
        store.update_media(|m| m.ducking_active = true);
        assert!(
            !store.finish_announce_if_idle(false),
            "must not release ducking when led_state is listening (concurrent wake)"
        );
        let snap = store.snapshot(None, None, false);
        assert_eq!(snap["station"]["announce_status"], "idle");
        assert_eq!(snap["station"]["led_state"], "listening");
        assert_eq!(snap["media"]["ducking_active"], true);

        // When led_state == "speaking" and fsm_state == "IDLE", finish_announce_if_idle(false) resets and releases ducking
        store.update_station(|st| {
            st.announce_status = "playing".to_string();
            st.led_state = "speaking".to_string();
        });
        assert!(store.finish_announce_if_idle(false));
        let snap2 = store.snapshot(None, None, false);
        assert_eq!(snap2["station"]["led_state"], "idle");
        assert_eq!(snap2["media"]["ducking_active"], false);
    }

    #[test]
    fn complete_thinking_step_preserves_meaningful_detail_and_serializes_args() {
        let mut steps = vec![ThinkingStep {
            id: "call_1".to_string(),
            kind: ThinkingStepKind::Command,
            label: "agent-browser: open nytimes.com".to_string(),
            detail: Some("agent-browser open https://nytimes.com".to_string()),
            args_json: Some("{\"code\":\"agent-browser open https://nytimes.com\"}".to_string()),
            result_preview: Some("Page loaded".to_string()),
            command: None,
            exit_code: None,
            error: None,
            status: ThinkingStepStatus::Running,
            started_at: 1000,
            finished_at: None,
            duration_ms: None,
        }];
        complete_thinking_step(&mut steps, "agent-browser: open nytimes.com", "completed", false);
        assert_eq!(steps[0].status, ThinkingStepStatus::Completed);
        assert_eq!(
            steps[0].detail.as_deref(),
            Some("agent-browser open https://nytimes.com"),
            "bare 'completed' must not overwrite existing meaningful detail"
        );
        let json = serde_json::to_value(&steps[0]).unwrap();
        assert_eq!(
            json["args_json"],
            "{\"code\":\"agent-browser open https://nytimes.com\"}"
        );
        assert_eq!(json["result_preview"], "Page loaded");
    }

    #[test]
    fn sanitize_bounds_omits_command_args_json_and_redacts_double_quoted_secrets() {
        // Command step with populated `command` drops redundant `args_json` and redacts secrets.
        let mut cmd_step = ThinkingStep {
            id: "cmd-1".into(),
            kind: ThinkingStepKind::Command,
            label: "bash".into(),
            detail: Some(r#"export OPENAI_API_KEY="my_super_secret_value""#.into()),
            args_json: Some(
                serde_json::json!({
                    "command": r#"export OPENAI_API_KEY="my_super_secret_value""#
                })
                .to_string(),
            ),
            result_preview: Some(r#"{"password":"my_secret_password"}"#.into()),
            command: Some(
                r#"export OPENAI_API_KEY="my_super_secret_value" && curl -d '{"password":"my_secret_password"}' https://example.com"#
                    .into(),
            ),
            exit_code: Some(0),
            error: None,
            status: ThinkingStepStatus::Completed,
            started_at: 1000,
            finished_at: Some(1050),
            duration_ms: Some(50),
        };
        cmd_step.sanitize_bounds();
        assert_eq!(cmd_step.args_json, None);
        let serialized_cmd = serde_json::to_string(&cmd_step).unwrap();
        assert!(!serialized_cmd.contains("my_super_secret_value"));
        assert!(!serialized_cmd.contains("my_secret_password"));

        // Non-command step (or command step without `command`) redacts JSON-escaped double-quoted secrets in `args_json`.
        let mut tool_step = ThinkingStep {
            id: "tool-1".into(),
            kind: ThinkingStepKind::Tool,
            label: "http_request".into(),
            detail: None,
            args_json: Some(
                serde_json::json!({
                    "cmd": r#"export OPENAI_API_KEY="my_super_secret_value""#,
                    "body": r#"curl -d '{"password":"my_secret_password"}' https://example.com"#,
                    "password": "direct_secret_password"
                })
                .to_string(),
            ),
            result_preview: None,
            command: None,
            exit_code: None,
            error: None,
            status: ThinkingStepStatus::Completed,
            started_at: 1000,
            finished_at: Some(1050),
            duration_ms: Some(50),
        };
        tool_step.sanitize_bounds();
        let args = tool_step.args_json.as_deref().unwrap();
        assert!(!args.contains("my_super_secret_value"), "leaked in {args}");
        assert!(!args.contains("my_secret_password"), "leaked in {args}");
        assert!(!args.contains("direct_secret_password"), "leaked in {args}");
        assert!(args.contains("[REDACTED]"));
    }

    #[test]
    fn list_tasks_breaks_updated_at_ties_by_task_id_desc() {
        let store = StateStore::new(false);
        let ts = "2026-04-01T12:00:00Z".to_string();
        {
            let mut g = store.inner.write().unwrap();
            for id in ["task_a", "task_c", "task_b"] {
                g.tasks.insert(
                    id.to_string(),
                    BackgroundTaskRecord {
                        task_id: id.to_string(),
                        title: id.to_string(),
                        status: "completed".to_string(),
                        kind: TASK_KIND_BACKGROUND.to_string(),
                        summary: String::new(),
                        progress: String::new(),
                        created_at: ts.clone(),
                        updated_at: ts.clone(),
                        error: None,
                        current_step: None,
                        reasoning_preview: None,
                        steps: Vec::new(),
                        output_tail: None,
                        approval_id: None,
                        elapsed_sec: None,
                    },
                );
            }
        }
        let ids: Vec<String> = store
            .list_tasks(true)
            .into_iter()
            .map(|t| t.task_id)
            .collect();
        assert_eq!(ids, vec!["task_c", "task_b", "task_a"]);
    }
}
