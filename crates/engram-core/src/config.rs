use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize, Serializer};
use url::Url;

const PLACEHOLDER_HOSTS: &[&str] = &[
    "",
    "192.168.x.x",
    "192.168.0.x",
    "0.0.0.0",
    "placeholder",
    "mock",
    "none",
    "unset",
];

const LOOPBACK_HOSTS: &[&str] = &["127.0.0.1", "localhost", "::1"];

/// Secret string wrapper that always redacts itself during `Serialize` and `Debug`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretString {
    raw: String,
    redacted_label: &'static str,
}

impl SecretString {
    pub fn new(raw: impl Into<String>, redacted_label: &'static str) -> Self {
        Self {
            raw: raw.into(),
            redacted_label,
        }
    }

    pub fn secret(raw: impl Into<String>) -> Self {
        Self::new(raw, "***")
    }

    pub fn configured(raw: impl Into<String>) -> Self {
        Self::new(raw, "<configured>")
    }

    pub fn expose(&self) -> &str {
        &self.raw
    }

    pub fn is_empty(&self) -> bool {
        self.raw.trim().is_empty()
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.raw.is_empty() {
            f.write_str("\"\"")
        } else {
            write!(f, "{:?}", self.redacted_label)
        }
    }
}

impl Serialize for SecretString {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.raw.is_empty() {
            serializer.serialize_str("")
        } else {
            serializer.serialize_str(self.redacted_label)
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StationConfig {
    pub ip: SecretString,
    pub mac: SecretString,
    pub esphome_port: u16,
    pub noise_psk: SecretString,
    pub reconnect_min_sec: f64,
    pub reconnect_max_sec: f64,
    pub mock_mode: bool,
    pub room_correction_url: String,
    pub room_correction_timeout_secs: u64,
}

impl Default for StationConfig {
    fn default() -> Self {
        Self {
            ip: SecretString::configured(""),
            mac: SecretString::configured(""),
            esphome_port: 6053,
            noise_psk: SecretString::secret(""),
            reconnect_min_sec: 1.0,
            reconnect_max_sec: 30.0,
            mock_mode: false,
            room_correction_url: String::new(),
            room_correction_timeout_secs: 90,
        }
    }
}

impl StationConfig {
    pub fn is_configured(&self) -> bool {
        if self.mock_mode {
            return false;
        }
        let normalized = self.ip.expose().trim().to_ascii_lowercase();
        !PLACEHOLDER_HOSTS.contains(&normalized.as_str()) && !normalized.contains("x.x")
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub public_port: u16,
    pub admin_host: String,
    pub admin_port: u16,
    pub admin_public_port: u16,
    pub admin_public_url: String,
    pub admin_token: SecretString,
    pub announce_public_base_url: String,
    pub announce_public_host: String,
    pub announce_public_port: u16,
    pub tts_clip_ttl_sec: f64,
    pub log_level: String,
    pub demo_mode: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".to_string(),
            port: 8095,
            public_port: 18095,
            admin_host: "127.0.0.1".to_string(),
            admin_port: 8099,
            admin_public_port: 18099,
            admin_public_url: String::new(),
            admin_token: SecretString::secret(""),
            announce_public_base_url: String::new(),
            announce_public_host: String::new(),
            announce_public_port: 18095,
            tts_clip_ttl_sec: 60.0,
            log_level: "INFO".to_string(),
            demo_mode: false,
        }
    }
}

impl ServerConfig {
    pub fn is_valid_lan_host(host: &str) -> bool {
        let normalized = host.trim().to_ascii_lowercase();
        if normalized.is_empty()
            || PLACEHOLDER_HOSTS.contains(&normalized.as_str())
            || LOOPBACK_HOSTS.contains(&normalized.as_str())
        {
            return false;
        }
        !normalized.contains("x.x")
    }

    pub fn is_announce_host_configured(&self) -> bool {
        let base = self.announce_public_base_url.trim();
        if !base.is_empty() {
            if let Ok(parsed) = Url::parse(base) {
                if (parsed.scheme() == "http" || parsed.scheme() == "https")
                    && parsed.host_str().is_some()
                {
                    return Self::is_valid_lan_host(parsed.host_str().unwrap_or(""));
                }
            }
            return false;
        }
        Self::is_valid_lan_host(&self.announce_public_host)
    }

    pub fn announce_base_url(&self) -> Result<String, String> {
        let base = self.announce_public_base_url.trim();
        if !base.is_empty() {
            if let Ok(parsed) = Url::parse(base) {
                if (parsed.scheme() == "http" || parsed.scheme() == "https")
                    && parsed
                        .host_str()
                        .map(Self::is_valid_lan_host)
                        .unwrap_or(false)
                {
                    return Ok(base.trim_end_matches('/').to_string());
                }
            }
            return Err(
                "ANNOUNCE_PUBLIC_BASE_URL must be an http/https URL with a reachable LAN host (not localhost or 127.0.0.1)"
                    .to_string(),
            );
        }
        let host = self.announce_public_host.trim();
        if Self::is_valid_lan_host(host) {
            return Ok(format!("http://{host}:{}", self.announce_public_port));
        }
        Err(
            "ANNOUNCE_PUBLIC_HOST / ANNOUNCE_PUBLIC_BASE_URL is not configured; Chromecast requires a LAN host/IP (not 127.0.0.1 or localhost)"
                .to_string(),
        )
    }

    pub fn cast_stream_url_for(&self, session_token: &str, transport: &str) -> Result<String, String> {
        let base = self.announce_base_url()?;
        if transport == "hls" {
            Ok(format!("{base}/cast/{session_token}/hls/index.m3u8"))
        } else {
            Ok(format!("{base}/cast/{session_token}/stream.mp4"))
        }
    }

    pub fn announce_url_for(&self, clip_id: &str) -> String {
        let base = self.announce_public_base_url.trim();
        if !base.is_empty() {
            return format!("{}/tts/{clip_id}.wav", base.trim_end_matches('/'));
        }
        let host = self.announce_public_host.trim();
        if Self::is_valid_lan_host(host) {
            return format!("http://{host}:{}/tts/{clip_id}.wav", self.announce_public_port);
        }
        format!("http://127.0.0.1:{}/tts/{clip_id}.wav", self.port)
    }

    pub fn admin_ui_public_url(&self) -> Option<String> {
        let explicit = self.admin_public_url.trim();
        if !explicit.is_empty() {
            if let Ok(parsed) = Url::parse(explicit) {
                if matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some() {
                    return Some(explicit.to_string());
                }
            }
        }
        let host = self.announce_public_host.trim();
        if Self::is_valid_lan_host(host) {
            if self.admin_public_port == 80 {
                return Some(format!("http://{host}/"));
            }
            return Some(format!("http://{host}:{}/", self.admin_public_port));
        }
        None
    }
}

pub const DEFAULT_OPENCODE_PROVIDER: &str = "qwen";
pub const DEFAULT_OPENCODE_REGION: &str = "ap-southeast-1";
pub const DEFAULT_OPENCODE_WORKING_MODEL: &str = "qwen3.8-omni-flash";
pub const DEFAULT_OPENCODE_FRONT_EFFORT: &str = "none";
pub const DEFAULT_OPENCODE_BRAIN_EFFORT: &str = "low";
pub const DEFAULT_OPENCODE_INTERACTIVE_EFFORT: &str = "low";
pub const DEFAULT_OPENCODE_BACKGROUND_EFFORT: &str = "low";
pub const VALID_OPENCODE_EFFORTS: &[&str] = &["none", "low", "medium", "high"];
pub const DEFAULT_REALTIME_MODEL: &str = "qwen3.8-omni-flash-realtime";
pub const DEFAULT_REALTIME_VOICE: &str = "Tina";
pub const DEFAULT_REALTIME_TURN_DETECTION: &str = "semantic_vad";

/// Derive the Alibaba Cloud Model Studio OpenAI-compatible HTTP base URL when `base_url` is empty
/// and `workspace_id` is configured.
pub fn derive_qwen_base_url(base_url: &str, workspace_id: &str, region: &str) -> String {
    let explicit = base_url.trim().trim_end_matches('/');
    if !explicit.is_empty() {
        return explicit.to_string();
    }
    let ws_id = workspace_id.trim();
    if ws_id.is_empty() {
        return String::new();
    }
    let reg = if region.trim().is_empty() {
        DEFAULT_OPENCODE_REGION
    } else {
        region.trim()
    };
    format!("https://{ws_id}.{reg}.maas.aliyuncs.com/compatible-mode/v1")
}

/// Derive the Alibaba Cloud Model Studio Realtime WebSocket URL when `ws_url` is empty
/// and `workspace_id` is configured.
pub fn derive_qwen_realtime_ws_url(ws_url: &str, workspace_id: &str, region: &str) -> String {
    let explicit = ws_url.trim();
    if !explicit.is_empty() {
        return explicit.to_string();
    }
    let ws_id = workspace_id.trim();
    if ws_id.is_empty() {
        return String::new();
    }
    let reg = if region.trim().is_empty() {
        DEFAULT_OPENCODE_REGION
    } else {
        region.trim()
    };
    format!("wss://{ws_id}.{reg}.maas.aliyuncs.com/api-ws/v1/realtime")
}

/// Normalize `opencode.working_model`: the `-realtime` model is Realtime WebSocket-only and
/// must be normalized to the HTTP Chat Completions sibling `qwen3.8-omni-flash`.
pub fn normalize_opencode_working_model(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return DEFAULT_OPENCODE_WORKING_MODEL.to_string();
    }
    if trimmed.eq_ignore_ascii_case(DEFAULT_REALTIME_MODEL) {
        tracing::warn!(
            "opencode.working_model was set to '{}' (Realtime WebSocket only); normalizing to '{}'",
            trimmed,
            DEFAULT_OPENCODE_WORKING_MODEL
        );
        return DEFAULT_OPENCODE_WORKING_MODEL.to_string();
    }
    trimmed.to_string()
}

/// Normalize `opencode.interactive_effort` / `opencode.background_effort`.
/// Accepts `"none" | "low" | "medium" | "high"`; invalid or empty values fall back to `default`.
pub fn normalize_effort(raw: &str, default: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return default.to_string();
    }
    if VALID_OPENCODE_EFFORTS.contains(&trimmed.as_str()) {
        trimmed
    } else {
        tracing::warn!(
            "Invalid OpenCode effort {:?}; expected one of: {}; falling back to {:?}",
            raw,
            VALID_OPENCODE_EFFORTS.join(", "),
            default
        );
        default.to_string()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct OpenCodeConfig {
    pub transport: String, // "managed" | "http"
    pub bin_path: String,
    pub port: u16,
    pub server_url: String,
    pub server_password: SecretString,
    pub workdir: PathBuf,
    pub opencode_home: PathBuf,
    pub skills_dir: PathBuf,
    pub provider: String,
    pub api_key: SecretString,
    pub region: String,
    pub workspace_id: String,
    pub base_url: String,
    /// HTTP Chat Completions model for interactive sessions, tool use, realtime delegation,
    /// and background tasks. Defaults to `"qwen3.8-omni-flash"`.
    pub working_model: String,
    /// Optional fast conversational front model (empty falls back to `working_model`).
    pub front_model: String,
    /// Reasoning effort for `voice_front` / `engram_voice` (defaults to `"none"`).
    pub front_effort: String,
    /// Optional heavier brain/worker model (empty falls back to `working_model`).
    pub brain_model: String,
    /// Reasoning effort for `engram_worker` (falls back to `background_effort`, default `"low"`).
    pub brain_effort: String,
    pub interactive_effort: String,
    pub background_effort: String,
    pub tool_choice: String,
    pub reasoning_summary: String,
    pub permission_mode: String, // "allow" | "ask" | "read-only"
    pub tool_progress_feedback_sec: f64,
    pub approval_timeout_sec: f64,
    pub settings_file: PathBuf,
    pub mock_mode: bool,
    /// Trigger session compaction when last turn input tokens >= threshold (0 = disabled).
    pub voice_thread_compact_tokens: u64,
    /// Trigger session compaction after N turns since session start/last compact (0 = disabled).
    pub voice_thread_compact_turns: u32,
    /// Rotate to a fresh voice session when effective tokens >= threshold (0 = disabled).
    pub voice_thread_rotate_max_tokens: u64,
    /// Rotate to a fresh voice session after N total turns (0 = disabled).
    pub voice_thread_rotate_max_turns: u32,
    /// Rotate to a fresh voice session once session age reaches N hours (0 = disabled).
    pub voice_thread_rotate_max_age_hours: u64,
    /// Dialogue idle duration (seconds) before soft idle rotation is eligible (0 = disabled).
    pub voice_thread_rotate_idle_sec: f64,
    /// Soft effective-token threshold for idle-only rotation (0 = disabled).
    pub voice_thread_rotate_soft_tokens: u64,
    /// Soft dialogue-turn threshold for idle-only rotation (0 = disabled).
    pub voice_thread_rotate_soft_turns: u32,
    /// Idle hours before closing a small active thread (>= 1 turn; 0 = disabled).
    pub voice_thread_stale_idle_hours: u64,
    /// Idle delay (seconds) after returning to Idle before running background session maintenance.
    pub voice_thread_maintenance_idle_sec: f64,
}

impl Default for OpenCodeConfig {
    fn default() -> Self {
        Self {
            transport: "managed".to_string(),
            bin_path: "opencode".to_string(),
            port: 4096,
            server_url: String::new(),
            server_password: SecretString::secret(""),
            workdir: PathBuf::from("/workspace"),
            opencode_home: PathBuf::from("/var/lib/engram/opencode"),
            skills_dir: PathBuf::from("/var/lib/engram/skills"),
            provider: DEFAULT_OPENCODE_PROVIDER.to_string(),
            api_key: SecretString::secret(""),
            region: DEFAULT_OPENCODE_REGION.to_string(),
            workspace_id: String::new(),
            base_url: String::new(),
            working_model: DEFAULT_OPENCODE_WORKING_MODEL.to_string(),
            front_model: String::new(),
            front_effort: DEFAULT_OPENCODE_FRONT_EFFORT.to_string(),
            brain_model: String::new(),
            brain_effort: DEFAULT_OPENCODE_BRAIN_EFFORT.to_string(),
            interactive_effort: DEFAULT_OPENCODE_INTERACTIVE_EFFORT.to_string(),
            background_effort: DEFAULT_OPENCODE_BACKGROUND_EFFORT.to_string(),
            tool_choice: "auto".to_string(),
            reasoning_summary: DEFAULT_OPENCODE_REASONING_SUMMARY.to_string(),
            permission_mode: "allow".to_string(),
            tool_progress_feedback_sec: DEFAULT_TOOL_PROGRESS_FEEDBACK_SEC,
            approval_timeout_sec: 30.0,
            settings_file: PathBuf::from("/var/lib/engram/data/opencode_settings.json"),
            mock_mode: false,
            voice_thread_compact_tokens: 160_000,
            voice_thread_compact_turns: 40,
            voice_thread_rotate_max_tokens: 320_000,
            voice_thread_rotate_max_turns: 100,
            voice_thread_rotate_max_age_hours: 24,
            voice_thread_rotate_idle_sec: 600.0,
            voice_thread_rotate_soft_tokens: 60_000,
            voice_thread_rotate_soft_turns: 12,
            voice_thread_stale_idle_hours: 4,
            voice_thread_maintenance_idle_sec: 15.0,
        }
    }
}

impl OpenCodeConfig {
    pub fn resolved_base_url(&self) -> String {
        derive_qwen_base_url(&self.base_url, &self.workspace_id, &self.region)
    }

    pub fn resolved_realtime_ws_url(&self, voice: &VoiceConfig) -> String {
        derive_qwen_realtime_ws_url(&voice.realtime_ws_url, &self.workspace_id, &self.region)
    }

    pub fn resolved_server_url(&self) -> String {
        let explicit = self.server_url.trim().trim_end_matches('/');
        if !explicit.is_empty() {
            explicit.to_string()
        } else {
            format!("http://127.0.0.1:{}", self.port)
        }
    }

    pub fn resolved_provider(&self) -> &str {
        let provider = self.provider.trim();
        if provider.is_empty() {
            DEFAULT_OPENCODE_PROVIDER
        } else {
            provider
        }
    }

    pub fn resolved_front_model(&self) -> String {
        let raw = self.front_model.trim();
        if raw.is_empty() {
            normalize_opencode_working_model(&self.working_model)
        } else {
            normalize_opencode_working_model(raw)
        }
    }

    pub fn resolved_front_effort(&self) -> String {
        normalize_effort(&self.front_effort, DEFAULT_OPENCODE_FRONT_EFFORT)
    }

    pub fn resolved_brain_model(&self) -> String {
        let raw = self.brain_model.trim();
        if raw.is_empty() {
            normalize_opencode_working_model(&self.working_model)
        } else {
            normalize_opencode_working_model(raw)
        }
    }

    pub fn resolved_brain_effort(&self) -> String {
        let fallback = normalize_effort(&self.background_effort, DEFAULT_OPENCODE_BRAIN_EFFORT);
        if self.brain_effort.trim().is_empty() {
            fallback
        } else {
            normalize_effort(&self.brain_effort, &fallback)
        }
    }

    pub fn full_working_model_id(&self) -> String {
        let provider = self.resolved_provider();
        let model = normalize_opencode_working_model(&self.working_model);
        format!("{provider}/{model}")
    }

    pub fn full_front_model_id(&self) -> String {
        format!("{}/{}", self.resolved_provider(), self.resolved_front_model())
    }

    pub fn full_brain_model_id(&self) -> String {
        format!("{}/{}", self.resolved_provider(), self.resolved_brain_model())
    }

    /// Model variant configured without `tool_choice` in `opencode.json` for tool-free calls
    /// such as background memory consolidation.
    pub fn full_notools_model_id(&self) -> String {
        format!("{}-notools", self.full_working_model_id())
    }

    pub fn config_json_path(&self) -> PathBuf {
        self.opencode_home.join("opencode.json")
    }

    pub fn agent_browser_config_path(&self) -> PathBuf {
        self.opencode_home.join("agent-browser.config.json")
    }

    pub fn agent_browser_socket_dir(&self) -> PathBuf {
        self.opencode_home.join("agent-browser-sockets")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VoicePipelineMode {
    #[default]
    Local,
    #[serde(alias = "codex_realtime", alias = "codex-realtime")]
    Realtime,
}

impl VoicePipelineMode {
    pub fn from_env_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "realtime" | "codex_realtime" | "codex-realtime" => Self::Realtime,
            _ => Self::Local,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Realtime => "realtime",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TtsNormalizationMode {
    None,
    #[default]
    Tts,
    ChatAndTts,
}

impl TtsNormalizationMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "tts" => Some(Self::Tts),
            "chat_and_tts" => Some(Self::ChatAndTts),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Tts => "tts",
            Self::ChatAndTts => "chat_and_tts",
        }
    }

    pub fn normalizes_tts(self) -> bool {
        matches!(self, Self::Tts | Self::ChatAndTts)
    }

    pub fn normalizes_chat(self) -> bool {
        matches!(self, Self::ChatAndTts)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TtsChunkerSettings {
    pub min_first_chars: usize,
    pub min_first_words: usize,
    pub min_next_chars: usize,
    pub clause_split_chars: usize,
    pub short_message_max_chars: usize,
}

impl Default for TtsChunkerSettings {
    fn default() -> Self {
        Self {
            min_first_chars: 36,
            min_first_words: 5,
            min_next_chars: 12,
            clause_split_chars: 80,
            short_message_max_chars: 60,
        }
    }
}

impl TtsChunkerSettings {
    pub fn sanitized(self) -> Self {
        Self {
            min_first_chars: self.min_first_chars.clamp(10, 150),
            min_first_words: self.min_first_words.clamp(1, 12),
            min_next_chars: self.min_next_chars.clamp(10, 250),
            clause_split_chars: self.clause_split_chars.clamp(30, 350),
            short_message_max_chars: self.short_message_max_chars.clamp(20, 300),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(10..=150).contains(&self.min_first_chars) {
            return Err("tts_chunker_min_first_chars_out_of_range".to_string());
        }
        if !(1..=12).contains(&self.min_first_words) {
            return Err("tts_chunker_min_first_words_out_of_range".to_string());
        }
        if !(10..=250).contains(&self.min_next_chars) {
            return Err("tts_chunker_min_next_chars_out_of_range".to_string());
        }
        if !(30..=350).contains(&self.clause_split_chars) {
            return Err("tts_chunker_clause_split_chars_out_of_range".to_string());
        }
        if !(20..=300).contains(&self.short_message_max_chars) {
            return Err("tts_chunker_short_message_max_chars_out_of_range".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TtsSilenceTrimSettings {
    pub threshold: f64,
    pub lead_pad_ms: u32,
    pub trail_pad_ms: u32,
    pub fade_ms: u32,
}

impl Default for TtsSilenceTrimSettings {
    fn default() -> Self {
        Self {
            threshold: 0.008,
            lead_pad_ms: 30,
            trail_pad_ms: 50,
            fade_ms: 5,
        }
    }
}

impl TtsSilenceTrimSettings {
    pub fn sanitized(self) -> Self {
        let threshold = if self.threshold.is_finite() {
            self.threshold.clamp(0.001, 0.1)
        } else {
            0.008
        };
        Self {
            threshold,
            lead_pad_ms: self.lead_pad_ms.clamp(0, 200),
            trail_pad_ms: self.trail_pad_ms.clamp(0, 300),
            fade_ms: self.fade_ms.clamp(0, 50),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if !self.threshold.is_finite() || !(0.001..=0.1).contains(&self.threshold) {
            return Err("tts_silence_threshold_out_of_range".to_string());
        }
        if self.lead_pad_ms > 200 {
            return Err("tts_silence_lead_pad_ms_out_of_range".to_string());
        }
        if self.trail_pad_ms > 300 {
            return Err("tts_silence_trail_pad_ms_out_of_range".to_string());
        }
        if self.fade_ms > 50 {
            return Err("tts_silence_fade_ms_out_of_range".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct VoiceConfig {
    pub models_dir: PathBuf,
    pub vad_threshold: f64,
    pub vad_min_speech_ms: u32,
    pub vad_silence_end_ms: u32,
    pub vad_no_speech_timeout_sec: f64,
    pub vad_max_utterance_sec: f64,
    pub stt_engine: String,
    pub stt_model: String,
    pub stt_quantization: String,
    pub tts_engine: String,
    pub tts_voice: String,
    pub tts_speaker: String,
    pub tts_speed: f64,
    pub tts_steps: u32,
    pub tts_sample_rate: u32,
    pub tts_streaming_single_http: bool,
    pub tts_normalization: TtsNormalizationMode,
    pub tts_chunker: TtsChunkerSettings,
    pub tts_silence_trim: TtsSilenceTrimSettings,
    pub pipeline_mode: VoicePipelineMode,
    pub realtime_api_key: SecretString,
    pub realtime_model: String,
    pub realtime_ws_url: String,
    pub realtime_voice: String,
    pub realtime_turn_detection: String,
    pub realtime_fallback_local: bool,
    pub realtime_prompt: String,
    pub realtime_idle_timeout_sec: f64,
    pub realtime_input_gain: f32,
    pub realtime_agc_max_gain: f32,
    pub realtime_noise_gate_peak: u16,
    pub realtime_output_gain: f32,
    pub voice_settings_file: PathBuf,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            models_dir: PathBuf::from("/var/lib/engram/models"),
            vad_threshold: 0.45,
            vad_min_speech_ms: 150,
            vad_silence_end_ms: 900,
            vad_no_speech_timeout_sec: 6.0,
            vad_max_utterance_sec: 45.0,
            stt_engine: "gigaam_onnx".to_string(),
            stt_model: "v4_e2e_ctc".to_string(),
            stt_quantization: "int8".to_string(),
            tts_engine: "supertonic".to_string(),
            tts_voice: "F1".to_string(),
            tts_speaker: "baya".to_string(),
            tts_speed: 1.05,
            tts_steps: 5,
            tts_sample_rate: 24000,
            tts_streaming_single_http: true,
            tts_normalization: TtsNormalizationMode::Tts,
            tts_chunker: TtsChunkerSettings::default(),
            tts_silence_trim: TtsSilenceTrimSettings::default(),
            pipeline_mode: VoicePipelineMode::Local,
            realtime_api_key: SecretString::secret(""),
            realtime_model: DEFAULT_REALTIME_MODEL.to_string(),
            realtime_ws_url: String::new(),
            realtime_voice: DEFAULT_REALTIME_VOICE.to_string(),
            realtime_turn_detection: DEFAULT_REALTIME_TURN_DETECTION.to_string(),
            realtime_fallback_local: true,
            realtime_prompt: "Ты голосовой ассистент ENGRAM для умного дома. Отвечай кратко, естественно и по делу на русском языке, без markdown-разметки.".to_string(),
            realtime_idle_timeout_sec: 600.0,
            realtime_input_gain: 3.0,
            realtime_agc_max_gain: 48.0,
            realtime_noise_gate_peak: crate::opencode::realtime_ws::DEFAULT_NOISE_GATE_PEAK,
            realtime_output_gain: DEFAULT_REALTIME_OUTPUT_GAIN,
            voice_settings_file: PathBuf::from("/var/lib/engram/data/voice_settings.json"),
        }
    }
}

pub const VALID_STT_ENGINES: &[&str] = &["gigaam_onnx", "faster_whisper"];
pub const VALID_STT_QUANTIZATIONS: &[&str] = &["int8", "none"];
pub const VALID_TTS_ENGINES: &[&str] = &["supertonic", "silero", "piper"];
pub const VALID_SUPERTONIC_VOICES: &[&str] = &[
    "M1", "M2", "M3", "M4", "M5", "F1", "F2", "F3", "F4", "F5",
];
pub const VALID_TTS_SAMPLE_RATES: &[u32] = &[16000, 22050, 24000, 44100];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VoiceLocalVadSettings {
    pub threshold: f64,
    pub min_speech_ms: u32,
    pub silence_end_ms: u32,
    pub no_speech_timeout_sec: f64,
    pub max_utterance_sec: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceLocalSttSettings {
    pub engine: String,
    pub model: String,
    pub quantization: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VoiceLocalTtsSettings {
    pub engine: String,
    pub voice: String,
    pub speaker: String,
    pub speed: f64,
    pub steps: u32,
    pub sample_rate: u32,
    #[serde(default)]
    pub normalization: TtsNormalizationMode,
    #[serde(default)]
    pub chunker: TtsChunkerSettings,
    #[serde(default)]
    pub silence_trim: TtsSilenceTrimSettings,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VoiceLocalSettings {
    pub vad: VoiceLocalVadSettings,
    pub stt: VoiceLocalSttSettings,
    pub tts: VoiceLocalTtsSettings,
}

impl VoiceLocalSettings {
    pub fn from_voice_config(cfg: &VoiceConfig) -> Self {
        Self {
            vad: VoiceLocalVadSettings {
                threshold: cfg.vad_threshold,
                min_speech_ms: cfg.vad_min_speech_ms,
                silence_end_ms: cfg.vad_silence_end_ms,
                no_speech_timeout_sec: cfg.vad_no_speech_timeout_sec,
                max_utterance_sec: cfg.vad_max_utterance_sec,
            },
            stt: VoiceLocalSttSettings {
                engine: cfg.stt_engine.clone(),
                model: cfg.stt_model.clone(),
                quantization: cfg.stt_quantization.clone(),
            },
            tts: VoiceLocalTtsSettings {
                engine: cfg.tts_engine.clone(),
                voice: cfg.tts_voice.clone(),
                speaker: cfg.tts_speaker.clone(),
                speed: cfg.tts_speed,
                steps: cfg.tts_steps,
                sample_rate: cfg.tts_sample_rate,
                normalization: cfg.tts_normalization,
                chunker: cfg.tts_chunker,
                silence_trim: cfg.tts_silence_trim,
            },
        }
    }

    pub fn apply_to_voice_config(&self, cfg: &mut VoiceConfig) {
        cfg.vad_threshold = self.vad.threshold;
        cfg.vad_min_speech_ms = self.vad.min_speech_ms;
        cfg.vad_silence_end_ms = self.vad.silence_end_ms;
        cfg.vad_no_speech_timeout_sec = self.vad.no_speech_timeout_sec;
        cfg.vad_max_utterance_sec = self.vad.max_utterance_sec;
        cfg.stt_engine = self.stt.engine.clone();
        cfg.stt_model = self.stt.model.clone();
        cfg.stt_quantization = self.stt.quantization.clone();
        cfg.tts_engine = self.tts.engine.clone();
        cfg.tts_voice = self.tts.voice.clone();
        cfg.tts_speaker = self.tts.speaker.clone();
        cfg.tts_speed = self.tts.speed;
        cfg.tts_steps = self.tts.steps;
        cfg.tts_sample_rate = self.tts.sample_rate;
        cfg.tts_normalization = self.tts.normalization;
        cfg.tts_chunker = self.tts.chunker;
        cfg.tts_silence_trim = self.tts.silence_trim;
    }

    pub fn stt_or_tts_changed(&self, other: &Self) -> bool {
        self.stt != other.stt
            || self.tts.engine != other.tts.engine
            || self.tts.voice != other.tts.voice
            || self.tts.speaker != other.tts.speaker
            || (self.tts.speed - other.tts.speed).abs() > 1e-6
            || self.tts.steps != other.tts.steps
            || self.tts.sample_rate != other.tts.sample_rate
            || (self.tts.silence_trim.threshold - other.tts.silence_trim.threshold).abs() > 1e-6
            || self.tts.silence_trim.lead_pad_ms != other.tts.silence_trim.lead_pad_ms
            || self.tts.silence_trim.trail_pad_ms != other.tts.silence_trim.trail_pad_ms
            || self.tts.silence_trim.fade_ms != other.tts.silence_trim.fade_ms
    }

    pub fn normalize(&mut self) {
        self.stt.engine = self.stt.engine.trim().to_string();
        self.stt.model = self.stt.model.trim().to_string();
        self.stt.quantization = self.stt.quantization.trim().to_string();
        self.tts.engine = self.tts.engine.trim().to_string();
        self.tts.voice = self.tts.voice.trim().to_string();
        self.tts.speaker = self.tts.speaker.trim().to_string();
    }

    pub fn validate(&self) -> Result<(), String> {
        if !self.vad.threshold.is_finite() || !(0.05..=0.95).contains(&self.vad.threshold) {
            return Err("vad_threshold_out_of_range".to_string());
        }
        if !(50..=1000).contains(&self.vad.min_speech_ms) {
            return Err("vad_min_speech_ms_out_of_range".to_string());
        }
        if !(200..=2500).contains(&self.vad.silence_end_ms) {
            return Err("vad_silence_end_ms_out_of_range".to_string());
        }
        if !self.vad.no_speech_timeout_sec.is_finite()
            || !(1.0..=20.0).contains(&self.vad.no_speech_timeout_sec)
        {
            return Err("vad_no_speech_timeout_sec_out_of_range".to_string());
        }
        if !self.vad.max_utterance_sec.is_finite()
            || !(5.0..=120.0).contains(&self.vad.max_utterance_sec)
        {
            return Err("vad_max_utterance_sec_out_of_range".to_string());
        }
        if !VALID_STT_ENGINES.contains(&self.stt.engine.as_str()) {
            return Err("invalid_stt_engine".to_string());
        }
        if self.stt.model.is_empty() || self.stt.model.chars().any(char::is_control) {
            return Err("invalid_stt_model".to_string());
        }
        if !VALID_STT_QUANTIZATIONS.contains(&self.stt.quantization.as_str()) {
            return Err("invalid_stt_quantization".to_string());
        }
        if !VALID_TTS_ENGINES.contains(&self.tts.engine.as_str()) {
            return Err("invalid_tts_engine".to_string());
        }
        if !VALID_SUPERTONIC_VOICES.contains(&self.tts.voice.as_str()) {
            return Err("invalid_tts_voice".to_string());
        }
        if self.tts.speaker.is_empty() || self.tts.speaker.chars().any(char::is_control) {
            return Err("invalid_tts_speaker".to_string());
        }
        if !self.tts.speed.is_finite() || !(0.7..=2.0).contains(&self.tts.speed) {
            return Err("tts_speed_out_of_range".to_string());
        }
        if !(1..=100).contains(&self.tts.steps) {
            return Err("tts_steps_out_of_range".to_string());
        }
        if !VALID_TTS_SAMPLE_RATES.contains(&self.tts.sample_rate) {
            return Err("invalid_tts_sample_rate".to_string());
        }
        self.tts.chunker.validate()?;
        self.tts.silence_trim.validate()?;
        Ok(())
    }
}

impl VoiceConfig {
    pub fn is_realtime_configured(&self) -> bool {
        !self.realtime_api_key.is_empty()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MlWorkerConfig {
    pub url: String,
    pub timeout_sec: f64,
    pub vad_timeout_sec: f64,
    pub mock_mode: bool,
}

impl Default for MlWorkerConfig {
    fn default() -> Self {
        Self {
            url: "http://engram-ml-worker:8093".to_string(),
            timeout_sec: 60.0,
            vad_timeout_sec: 5.0,
            mock_mode: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaPlaybackMode {
    #[default]
    Link,
    Browser,
}

impl MediaPlaybackMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Link => "link",
            Self::Browser => "browser",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "link" => Some(Self::Link),
            "browser" => Some(Self::Browser),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserMusicService {
    #[default]
    YoutubeMusic,
    YandexMusic,
    VkMusic,
    Youtube,
    Auto,
}

impl BrowserMusicService {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::YoutubeMusic => "youtube_music",
            Self::YandexMusic => "yandex_music",
            Self::VkMusic => "vk_music",
            Self::Youtube => "youtube",
            Self::Auto => "auto",
        }
    }

    pub fn service_url(self) -> Option<&'static str> {
        match self {
            Self::YoutubeMusic => Some("https://music.youtube.com"),
            Self::YandexMusic => Some("https://music.yandex.ru"),
            Self::VkMusic => Some("https://vk.com/audio"),
            Self::Youtube => Some("https://www.youtube.com"),
            Self::Auto => None,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "youtube_music" => Some(Self::YoutubeMusic),
            "yandex_music" => Some(Self::YandexMusic),
            "vk_music" => Some(Self::VkMusic),
            "youtube" => Some(Self::Youtube),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

pub const DEFAULT_MEDIA_DUCK_VOLUME: u8 = 20;
pub const MIN_MEDIA_DUCK_VOLUME: u8 = 5;
pub const MAX_MEDIA_DUCK_VOLUME: u8 = 80;
pub const DEFAULT_APPROVAL_TIMEOUT_SEC: f64 = 15.0;
pub const MIN_APPROVAL_TIMEOUT_SEC: f64 = 5.0;
pub const MAX_APPROVAL_TIMEOUT_SEC: f64 = 60.0;
pub const DEFAULT_NOTIFY_IDLE_SILENCE_SEC: f64 = 1.5;
pub const MIN_NOTIFY_IDLE_SILENCE_SEC: f64 = 0.5;
pub const MAX_NOTIFY_IDLE_SILENCE_SEC: f64 = 10.0;
pub const DEFAULT_NOTIFY_COALESCE_WINDOW_SEC: f64 = 12.0;
pub const MIN_NOTIFY_COALESCE_WINDOW_SEC: f64 = 0.0;
pub const MAX_NOTIFY_COALESCE_WINDOW_SEC: f64 = 60.0;
pub const DEFAULT_TOOL_PROGRESS_FEEDBACK_SEC: f64 = 3.0;
pub const MIN_TOOL_PROGRESS_FEEDBACK_SEC: f64 = 1.0;
pub const MAX_TOOL_PROGRESS_FEEDBACK_SEC: f64 = 15.0;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaPlaybackSettings {
    pub mode: MediaPlaybackMode,
    pub browser_music_service: BrowserMusicService,
    pub duck_volume: u8,
    pub radio_fixed_gain_db: f64,
}

impl Default for MediaPlaybackSettings {
    fn default() -> Self {
        Self {
            mode: MediaPlaybackMode::default(),
            browser_music_service: BrowserMusicService::default(),
            duck_volume: DEFAULT_MEDIA_DUCK_VOLUME,
            radio_fixed_gain_db: DEFAULT_MEDIA_RADIO_FIXED_GAIN_DB,
        }
    }
}

impl MediaPlaybackSettings {
    pub fn from_media_config(cfg: &MediaConfig) -> Self {
        Self {
            mode: cfg.default_playback_mode,
            browser_music_service: cfg.default_browser_music_service,
            duck_volume: cfg
                .duck_volume_level
                .clamp(MIN_MEDIA_DUCK_VOLUME, MAX_MEDIA_DUCK_VOLUME),
            radio_fixed_gain_db: sanitize_media_radio_fixed_gain_db(cfg.radio_fixed_gain_db),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(MIN_MEDIA_DUCK_VOLUME..=MAX_MEDIA_DUCK_VOLUME).contains(&self.duck_volume) {
            return Err("duck_volume_out_of_range".to_string());
        }
        if !self.radio_fixed_gain_db.is_finite() {
            return Err("non_finite_value".to_string());
        }
        if !(MIN_MEDIA_RADIO_FIXED_GAIN_DB..=MAX_MEDIA_RADIO_FIXED_GAIN_DB)
            .contains(&self.radio_fixed_gain_db)
        {
            return Err("radio_fixed_gain_db_out_of_range".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenCodeRuntimeSettings {
    pub tool_progress_feedback_sec: f64,
}

impl Default for OpenCodeRuntimeSettings {
    fn default() -> Self {
        Self {
            tool_progress_feedback_sec: DEFAULT_TOOL_PROGRESS_FEEDBACK_SEC,
        }
    }
}

impl OpenCodeRuntimeSettings {
    pub fn from_opencode_config(cfg: &OpenCodeConfig) -> Self {
        let mut s = Self::default();
        if cfg.tool_progress_feedback_sec.is_finite() && cfg.tool_progress_feedback_sec > 0.0 {
            s.tool_progress_feedback_sec = cfg
                .tool_progress_feedback_sec
                .clamp(MIN_TOOL_PROGRESS_FEEDBACK_SEC, MAX_TOOL_PROGRESS_FEEDBACK_SEC);
        }
        s
    }

    pub fn validate(&self) -> Result<(), String> {
        if !self.tool_progress_feedback_sec.is_finite() {
            return Err("non_finite_value".to_string());
        }
        if !(MIN_TOOL_PROGRESS_FEEDBACK_SEC..=MAX_TOOL_PROGRESS_FEEDBACK_SEC)
            .contains(&self.tool_progress_feedback_sec)
        {
            return Err("tool_progress_feedback_sec_out_of_range".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceSettings {
    pub pipeline_mode: VoicePipelineMode,
}

/// Overlay a persisted JSON object onto `defaults` so newly added fields inherit `engram.yaml`
/// values when reading an older settings file. Only for structs without `#[serde(alias)]`.
fn load_json_settings_merged<T: Serialize + serde::de::DeserializeOwned>(
    path: &Path,
    defaults: T,
    label: &str,
) -> T {
    let raw = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return defaults,
        Err(err) => {
            tracing::warn!(
                "Failed to read {label} from {}: {err}; using defaults",
                path.display()
            );
            return defaults;
        }
    };
    let parsed = match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(serde_json::Value::Object(map)) => map,
        Ok(_) => {
            tracing::warn!(
                "Failed to parse {label} from {}: expected JSON object; using defaults",
                path.display()
            );
            return defaults;
        }
        Err(err) => {
            tracing::warn!(
                "Failed to parse {label} from {}: {err}; using defaults",
                path.display()
            );
            return defaults;
        }
    };
    let mut base = match serde_json::to_value(&defaults) {
        Ok(serde_json::Value::Object(map)) => map,
        _ => return defaults,
    };
    for (k, v) in parsed {
        base.insert(k, v);
    }
    match serde_json::from_value::<T>(serde_json::Value::Object(base)) {
        Ok(settings) => settings,
        Err(err) => {
            tracing::warn!(
                "Failed to parse {label} from {}: {err}; using defaults",
                path.display()
            );
            defaults
        }
    }
}

fn load_json_settings<T: serde::de::DeserializeOwned>(path: &Path, defaults: T, label: &str) -> T {
    let raw = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return defaults,
        Err(err) => {
            tracing::warn!(
                "Failed to read {label} from {}: {err}; using defaults",
                path.display()
            );
            return defaults;
        }
    };
    match serde_json::from_str::<T>(&raw) {
        Ok(settings) => settings,
        Err(err) => {
            tracing::warn!(
                "Failed to parse {label} from {}: {err}; using defaults",
                path.display()
            );
            defaults
        }
    }
}

fn save_json_settings<T: Serialize>(path: &Path, settings: &T, tmp_prefix: &str) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let content = serde_json::to_string_pretty(settings)?;
    let tmp_path = parent.join(format!(
        ".{tmp_prefix}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(content.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

pub fn load_media_playback_settings(
    path: &Path,
    defaults: MediaPlaybackSettings,
) -> MediaPlaybackSettings {
    let loaded = load_json_settings_merged(path, defaults, "media settings");
    if loaded.validate().is_ok() {
        loaded
    } else {
        defaults
    }
}

pub fn save_media_playback_settings(
    path: &Path,
    settings: &MediaPlaybackSettings,
) -> anyhow::Result<()> {
    save_json_settings(path, settings, "media_settings")
}

pub fn load_opencode_settings(
    path: &Path,
    defaults: OpenCodeRuntimeSettings,
) -> OpenCodeRuntimeSettings {
    let loaded = load_json_settings_merged(path, defaults, "opencode settings");
    if loaded.validate().is_ok() {
        loaded
    } else {
        defaults
    }
}

pub fn save_opencode_settings(
    path: &Path,
    settings: &OpenCodeRuntimeSettings,
) -> anyhow::Result<()> {
    save_json_settings(path, settings, "opencode_settings")
}

pub fn load_voice_settings(path: &Path, defaults: VoiceSettings) -> VoiceSettings {
    load_json_settings(path, defaults, "voice settings")
}

pub fn save_voice_settings(path: &Path, settings: &VoiceSettings) -> anyhow::Result<()> {
    save_json_settings(path, settings, "voice_settings")
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DialogueRuntimeSettings {
    pub mode: crate::dialogue::policy::DialogueMode,
    pub follow_up_min_sec: f32,
    pub follow_up_base_sec: f32,
    pub follow_up_ask_bonus_sec: f32,
    pub follow_up_max_sec: f32,
    pub follow_up_vad_threshold: f32,
    pub follow_up_vad_min_speech_ms: u32,
    pub closing_ack_mode: crate::dialogue::policy::ClosingAckMode,
    pub approval_timeout_sec: f64,
    pub notify_idle_silence_sec: f64,
    pub notify_coalesce_window_sec: f64,
}

impl Default for DialogueRuntimeSettings {
    fn default() -> Self {
        Self {
            mode: crate::dialogue::policy::DialogueMode::Continuous,
            follow_up_min_sec: 3.0,
            follow_up_base_sec: 4.0,
            follow_up_ask_bonus_sec: 3.0,
            follow_up_max_sec: 8.0,
            follow_up_vad_threshold: 0.55,
            follow_up_vad_min_speech_ms: 220,
            closing_ack_mode: crate::dialogue::policy::ClosingAckMode::Brief,
            approval_timeout_sec: DEFAULT_APPROVAL_TIMEOUT_SEC,
            notify_idle_silence_sec: DEFAULT_NOTIFY_IDLE_SILENCE_SEC,
            notify_coalesce_window_sec: DEFAULT_NOTIFY_COALESCE_WINDOW_SEC,
        }
    }
}

impl DialogueRuntimeSettings {
    pub fn from_dialogue_config(cfg: &DialogueConfig) -> Self {
        let mut s = Self::default();
        let base = cfg.follow_up_timeout_sec as f32;
        if base.is_finite() && base > 0.0 {
            if base < s.follow_up_min_sec {
                s.follow_up_min_sec = base;
                s.follow_up_base_sec = base;
                s.follow_up_max_sec = base;
                s.follow_up_ask_bonus_sec = 0.0;
            } else {
                s.follow_up_base_sec = base.clamp(s.follow_up_min_sec, s.follow_up_max_sec);
            }
        }
        if cfg.approval_timeout_sec.is_finite() && cfg.approval_timeout_sec > 0.0 {
            s.approval_timeout_sec = cfg
                .approval_timeout_sec
                .clamp(MIN_APPROVAL_TIMEOUT_SEC, MAX_APPROVAL_TIMEOUT_SEC);
        }
        if cfg.notify_idle_silence_sec.is_finite() && cfg.notify_idle_silence_sec >= 0.0 {
            s.notify_idle_silence_sec = cfg
                .notify_idle_silence_sec
                .clamp(MIN_NOTIFY_IDLE_SILENCE_SEC, MAX_NOTIFY_IDLE_SILENCE_SEC);
        }
        if cfg.notify_coalesce_window_sec.is_finite() && cfg.notify_coalesce_window_sec >= 0.0 {
            s.notify_coalesce_window_sec = cfg
                .notify_coalesce_window_sec
                .clamp(MIN_NOTIFY_COALESCE_WINDOW_SEC, MAX_NOTIFY_COALESCE_WINDOW_SEC);
        }
        s
    }

    pub fn validate(&self) -> Result<(), String> {
        if !self.follow_up_min_sec.is_finite()
            || !self.follow_up_base_sec.is_finite()
            || !self.follow_up_ask_bonus_sec.is_finite()
            || !self.follow_up_max_sec.is_finite()
            || !self.follow_up_vad_threshold.is_finite()
            || !self.approval_timeout_sec.is_finite()
            || !self.notify_idle_silence_sec.is_finite()
            || !self.notify_coalesce_window_sec.is_finite()
        {
            return Err("non_finite_value".to_string());
        }
        if !(1.0..=30.0).contains(&self.follow_up_min_sec) {
            return Err("follow_up_min_sec_out_of_range".to_string());
        }
        if !(1.0..=30.0).contains(&self.follow_up_base_sec) {
            return Err("follow_up_base_sec_out_of_range".to_string());
        }
        if !(2.0..=60.0).contains(&self.follow_up_max_sec) {
            return Err("follow_up_max_sec_out_of_range".to_string());
        }
        if self.follow_up_min_sec > self.follow_up_base_sec
            || self.follow_up_base_sec > self.follow_up_max_sec
        {
            return Err("follow_up_bounds_invalid".to_string());
        }
        if !(0.0..=20.0).contains(&self.follow_up_ask_bonus_sec) {
            return Err("follow_up_ask_bonus_sec_out_of_range".to_string());
        }
        if !(0.1..=0.95).contains(&self.follow_up_vad_threshold) {
            return Err("follow_up_vad_threshold_out_of_range".to_string());
        }
        if !(32..=2000).contains(&self.follow_up_vad_min_speech_ms) {
            return Err("follow_up_vad_min_speech_ms_out_of_range".to_string());
        }
        if !(MIN_APPROVAL_TIMEOUT_SEC..=MAX_APPROVAL_TIMEOUT_SEC)
            .contains(&self.approval_timeout_sec)
        {
            return Err("approval_timeout_sec_out_of_range".to_string());
        }
        if !(MIN_NOTIFY_IDLE_SILENCE_SEC..=MAX_NOTIFY_IDLE_SILENCE_SEC)
            .contains(&self.notify_idle_silence_sec)
        {
            return Err("notify_idle_silence_sec_out_of_range".to_string());
        }
        if !(MIN_NOTIFY_COALESCE_WINDOW_SEC..=MAX_NOTIFY_COALESCE_WINDOW_SEC)
            .contains(&self.notify_coalesce_window_sec)
        {
            return Err("notify_coalesce_window_sec_out_of_range".to_string());
        }
        Ok(())
    }
}

pub fn load_dialogue_settings(
    path: &Path,
    defaults: DialogueRuntimeSettings,
) -> DialogueRuntimeSettings {
    let loaded = load_json_settings_merged(path, defaults, "dialogue settings");
    if loaded.validate().is_ok() {
        loaded
    } else {
        defaults
    }
}

pub fn save_dialogue_settings(
    path: &Path,
    settings: &DialogueRuntimeSettings,
) -> anyhow::Result<()> {
    save_json_settings(path, settings, "dialogue_settings")
}

pub const DEFAULT_MEDIA_RADIO_FIXED_GAIN_DB: f64 = -7.0;
pub const MIN_MEDIA_RADIO_FIXED_GAIN_DB: f64 = -20.0;
pub const MAX_MEDIA_RADIO_FIXED_GAIN_DB: f64 = 10.0;

pub fn sanitize_media_radio_fixed_gain_db(raw: f64) -> f64 {
    if raw.is_finite() {
        raw.clamp(MIN_MEDIA_RADIO_FIXED_GAIN_DB, MAX_MEDIA_RADIO_FIXED_GAIN_DB)
    } else {
        DEFAULT_MEDIA_RADIO_FIXED_GAIN_DB
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaConfig {
    pub music_assistant_url: String,
    pub music_assistant_token: SecretString,
    pub music_assistant_auth_file: PathBuf,
    pub music_assistant_player_name: String,
    pub browser_bridge_url: String,
    pub browser_bridge_stream_url: String,
    pub duck_volume_level: u8,
    pub radio_fixed_gain_db: f64,
    pub media_cache_dir: PathBuf,
    pub media_cache_max_bytes: u64,
    pub media_cache_base_url: String,
    pub media_settings_file: PathBuf,
    pub browser_cast_file: PathBuf,
    pub default_playback_mode: MediaPlaybackMode,
    pub default_browser_music_service: BrowserMusicService,
    pub sendspin_preferred_format: String,
    pub browser_audio_idle_stop_sec: u64,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            music_assistant_url: "http://music-assistant:8095".to_string(),
            music_assistant_token: SecretString::secret(""),
            music_assistant_auth_file: PathBuf::from("/var/lib/engram/data/ma_auth.json"),
            music_assistant_player_name: "Яндекс Станция 2".to_string(),
            browser_bridge_url: "http://browser-audio-bridge:8098".to_string(),
            browser_bridge_stream_url: String::new(),
            duck_volume_level: 20,
            radio_fixed_gain_db: DEFAULT_MEDIA_RADIO_FIXED_GAIN_DB,
            media_cache_dir: PathBuf::from("/var/lib/engram/data/media_cache"),
            media_cache_max_bytes: 1_073_741_824,
            media_cache_base_url: "http://engram-core:8095".to_string(),
            media_settings_file: PathBuf::from("/var/lib/engram/data/media_settings.json"),
            browser_cast_file: PathBuf::from("/var/lib/engram/data/browser_cast.json"),
            default_playback_mode: MediaPlaybackMode::default(),
            default_browser_music_service: BrowserMusicService::default(),
            sendspin_preferred_format: "opus:48000:16:2".to_string(),
            browser_audio_idle_stop_sec: 180,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DialogueConfig {
    pub follow_up_timeout_sec: f64,
    pub approval_timeout_sec: f64,
    pub notify_idle_silence_sec: f64,
    pub notify_coalesce_window_sec: f64,
    pub notify_max_queue_size: usize,
    pub dialogue_settings_file: PathBuf,
}

impl Default for DialogueConfig {
    fn default() -> Self {
        Self {
            follow_up_timeout_sec: 4.0,
            approval_timeout_sec: 15.0,
            notify_idle_silence_sec: 1.5,
            notify_coalesce_window_sec: 12.0,
            notify_max_queue_size: 32,
            dialogue_settings_file: PathBuf::from("/var/lib/engram/data/dialogue_settings.json"),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct AppConfig {
    pub station: StationConfig,
    pub server: ServerConfig,
    pub opencode: OpenCodeConfig,
    pub voice: VoiceConfig,
    pub ml_worker: MlWorkerConfig,
    pub media: MediaConfig,
    pub dialogue: DialogueConfig,
    pub memory: MemoryConfig,
    pub t3: T3Config,
    pub bark: BarkConfig,
}

#[derive(Debug, Clone, Serialize)]
pub struct BarkConfig {
    pub server_url: String,
    pub public_hosts: Vec<String>,
    pub device_key: SecretString,
    pub default_group: String,
    pub default_sound: String,
    pub notify_background_tasks: bool,
    pub timeout_sec: f64,
}

impl Default for BarkConfig {
    fn default() -> Self {
        Self {
            server_url: "http://engram-bark:8080".to_string(),
            public_hosts: Vec::new(),
            device_key: SecretString::secret(""),
            default_group: "ENGRAM".to_string(),
            default_sound: String::new(),
            notify_background_tasks: true,
            timeout_sec: 10.0,
        }
    }
}

pub fn normalize_hostname(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let host_part = if trimmed.contains("://") {
        Url::parse(trimmed)
            .ok()
            .and_then(|u| u.host_str().map(ToString::to_string))?
    } else {
        let without_path = trimmed.split('/').next().unwrap_or(trimmed).trim();
        if let Some(rest) = without_path.strip_prefix('[') {
            rest.split(']').next().unwrap_or("").to_string()
        } else {
            without_path.split(':').next().unwrap_or("").to_string()
        }
    };
    let normalized = host_part.trim().trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

impl BarkConfig {
    pub fn is_configured(&self) -> bool {
        let url = self.server_url.trim();
        !url.is_empty() && !self.device_key.is_empty()
    }

    pub fn parse_public_hosts(raw: &str) -> Vec<String> {
        let mut out = Vec::new();
        for token in raw.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
            if let Some(host) = normalize_hostname(token) {
                if !out.contains(&host) {
                    out.push(host);
                }
            }
        }
        out
    }

    pub fn matches_public_host(&self, raw_host_header: &str) -> bool {
        if self.public_hosts.is_empty() {
            return false;
        }
        let Some(host) = normalize_hostname(raw_host_header) else {
            return false;
        };
        self.public_hosts.iter().any(|h| h == &host)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct T3Config {
    pub bridge_url: String,
    pub bridge_token: SecretString,
    pub connect_timeout_ms: u64,
    pub request_timeout_ms: u64,
    pub watch_poll_interval_sec: u64,
}

impl Default for T3Config {
    fn default() -> Self {
        Self {
            bridge_url: "http://host.docker.internal:18100".to_string(),
            bridge_token: SecretString::secret(String::new()),
            connect_timeout_ms: 2500,
            request_timeout_ms: 30_000,
            watch_poll_interval_sec: 5,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryConfig {
    pub obsidian_vault_path: PathBuf,
    pub local_embedding_model: String,
    pub hf_home: PathBuf,
    pub xdg_cache_home: PathBuf,
    pub voice_thread_file: PathBuf,
    pub db_path: PathBuf,
    pub history_retention_days: u32,
    pub obsidian_history_enabled: bool,
    pub qdrant_url: String,
    pub qdrant_collection: String,
    pub qdrant_api_key: SecretString,
    pub qdrant_mock: bool,
    pub consolidate_idle_sec: f64,
    pub consolidate_max_turns: usize,
    pub semantic_cache_file: PathBuf,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            obsidian_vault_path: PathBuf::from("/var/lib/engram/vault"),
            local_embedding_model: "Xenova/multilingual-e5-small".to_string(),
            hf_home: PathBuf::from("/var/lib/engram/models/hf"),
            xdg_cache_home: PathBuf::from("/var/lib/engram/models/xdg"),
            voice_thread_file: PathBuf::from("/var/lib/engram/data/voice_thread.json"),
            db_path: PathBuf::from("/var/lib/engram/data/engram.db"),
            history_retention_days: 365,
            obsidian_history_enabled: true,
            qdrant_url: "http://engram-qdrant:6333".to_string(),
            qdrant_collection: "engram_memory".to_string(),
            qdrant_api_key: SecretString::secret(""),
            qdrant_mock: false,
            consolidate_idle_sec: 60.0,
            consolidate_max_turns: 12,
            semantic_cache_file: PathBuf::from("/var/lib/engram/data/semantic_memory_cache.json"),
        }
    }
}

/// Sanitize `REALTIME_INPUT_GAIN` into `0.5..=8.0`, falling back to `3.0` on non-finite values.
pub fn sanitize_realtime_input_gain(raw: f64) -> f32 {
    if raw.is_finite() {
        (raw as f32).clamp(0.5, 8.0)
    } else {
        3.0
    }
}

/// Sanitize `REALTIME_AGC_MAX_GAIN` into `1.0..=64.0`, falling back to `48.0` on non-finite values.
pub fn sanitize_realtime_agc_max_gain(raw: f64) -> f32 {
    if raw.is_finite() {
        (raw as f32).clamp(1.0, 64.0)
    } else {
        48.0
    }
}

/// Sanitize `REALTIME_NOISE_GATE_PEAK` into `1..=4000`, falling back to
/// `DEFAULT_NOISE_GATE_PEAK` (55) when `0`.
pub fn sanitize_realtime_noise_gate_peak(raw: u16) -> u16 {
    if raw == 0 {
        crate::opencode::realtime_ws::DEFAULT_NOISE_GATE_PEAK
    } else {
        raw.clamp(1, 4000)
    }
}

pub const DEFAULT_REALTIME_OUTPUT_GAIN: f32 = 3.0;
pub const MIN_REALTIME_OUTPUT_GAIN: f64 = 0.5;
pub const MAX_REALTIME_OUTPUT_GAIN: f64 = 10.0;

/// Sanitize `REALTIME_OUTPUT_GAIN` into `0.5..=10.0`, falling back to `3.0` on non-finite values.
pub fn sanitize_realtime_output_gain(raw: f64) -> f32 {
    if raw.is_finite() {
        raw.clamp(MIN_REALTIME_OUTPUT_GAIN, MAX_REALTIME_OUTPUT_GAIN) as f32
    } else {
        DEFAULT_REALTIME_OUTPUT_GAIN
    }
}

/// Validate `voice.realtime.output_gain` at API boundaries (`0.5..=10.0`, finite).
pub fn validate_realtime_output_gain(raw: f64) -> Result<f32, String> {
    if !raw.is_finite() || !(MIN_REALTIME_OUTPUT_GAIN..=MAX_REALTIME_OUTPUT_GAIN).contains(&raw) {
        return Err("output_gain_out_of_range".to_string());
    }
    Ok(raw as f32)
}

impl AppConfig {
    pub fn load() -> Self {
        match Self::load_with_env() {
            Ok((cfg, _, _)) => cfg,
            Err(err) => {
                eprintln!("Configuration error: {err}");
                let merged: HashMap<String, String> = std::env::vars().collect();
                Self::load_from_map(&merged)
            }
        }
    }

    /// Load configuration using the full precedence chain:
    /// built-in defaults -> compose `ENGRAM_DEFAULT_*` -> `engram.yaml` -> explicit OS env.
    /// Returns the parsed `AppConfig`, the resolved env map (for templates & child processes),
    /// and the loaded YAML config path (if any).
    pub fn load_with_env() -> anyhow::Result<(Self, HashMap<String, String>, Option<PathBuf>)> {
        let os_env: HashMap<String, String> = std::env::vars().collect();
        let (merged, yaml_path) = crate::yaml_config::build_merged_env_map(&os_env)?;
        let cfg = Self::load_from_map(&merged);
        Ok((cfg, merged, yaml_path))
    }

    pub fn load_from_map(env: &HashMap<String, String>) -> Self {
        let get = |key: &str| -> Option<&str> {
            env.get(key)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
        };
        let get_str = |key: &str, default: &str| -> String {
            get(key).map(ToString::to_string).unwrap_or_else(|| default.to_string())
        };
        let get_bool = |key: &str, default: bool| -> bool {
            get(key).map(parse_bool).unwrap_or(default)
        };
        let get_u16 = |key: &str, default: u16| -> u16 {
            get(key).and_then(|v| v.parse().ok()).unwrap_or(default)
        };
        let get_u32 = |key: &str, default: u32| -> u32 {
            get(key).and_then(|v| v.parse().ok()).unwrap_or(default)
        };
        let get_u8 = |key: &str, default: u8| -> u8 {
            get(key).and_then(|v| v.parse().ok()).unwrap_or(default)
        };
        let get_u64 = |key: &str, default: u64| -> u64 {
            get(key).and_then(|v| v.parse().ok()).unwrap_or(default)
        };
        let get_usize = |key: &str, default: usize| -> usize {
            get(key).and_then(|v| v.parse().ok()).unwrap_or(default)
        };
        let get_f64 = |key: &str, default: f64| -> f64 {
            get(key).and_then(|v| v.parse().ok()).unwrap_or(default)
        };

        let public_port = get_u16("ENGRAM_PUBLIC_PORT", 18095);
        let announce_public_port = get("ANNOUNCE_PUBLIC_PORT")
            .and_then(|v| v.parse().ok())
            .unwrap_or(public_port);
        let admin_port = get_u16("ENGRAM_ADMIN_HTTP_PORT", 8099);
        let admin_public_port = get("ENGRAM_ADMIN_PUBLIC_PORT")
            .and_then(|v| v.parse().ok())
            .unwrap_or(admin_port);

        Self {
            station: StationConfig {
                ip: SecretString::configured(get_str("STATION_IP", "")),
                mac: SecretString::configured(get_str("STATION_MAC", "")),
                esphome_port: get_u16("STATION_ESPHOME_PORT", 6053),
                noise_psk: SecretString::secret(get_str("STATION_ESPHOME_NOISE_PSK", "")),
                reconnect_min_sec: get_f64("STATION_RECONNECT_MIN_SEC", 1.0),
                reconnect_max_sec: get_f64("STATION_RECONNECT_MAX_SEC", 30.0),
                mock_mode: get_bool("ENGRAM_STATION_MOCK", false),
                room_correction_url: get_str("STATION_ROOM_CORRECTION_URL", ""),
                room_correction_timeout_secs: get_u64("STATION_ROOM_CORRECTION_TIMEOUT_SECS", 90),
            },
            server: ServerConfig {
                host: get_str("ENGRAM_HOST", "0.0.0.0"),
                port: get_u16("ENGRAM_TTS_HTTP_PORT", 8095),
                public_port,
                admin_host: get_str("ENGRAM_ADMIN_HOST", "127.0.0.1"),
                admin_port,
                admin_public_port,
                admin_public_url: get_str("ENGRAM_ADMIN_PUBLIC_URL", ""),
                admin_token: SecretString::secret(get_str("ENGRAM_ADMIN_TOKEN", "")),
                announce_public_base_url: get_str("ANNOUNCE_PUBLIC_BASE_URL", ""),
                announce_public_host: get_str("ANNOUNCE_PUBLIC_HOST", ""),
                announce_public_port,
                tts_clip_ttl_sec: get_f64("ENGRAM_TTS_CLIP_TTL_SEC", 60.0),
                log_level: get_str("ENGRAM_LOG_LEVEL", "INFO"),
                demo_mode: get_bool("ENGRAM_DEMO_MODE", false),
            },
            opencode: OpenCodeConfig {
                transport: get_str("OPENCODE_TRANSPORT", "managed")
                    .trim()
                    .to_ascii_lowercase(),
                bin_path: get_str("OPENCODE_BIN", "opencode"),
                port: get_u16("OPENCODE_PORT", 4096),
                server_url: get_str("OPENCODE_SERVER_URL", ""),
                server_password: SecretString::secret(
                    get("OPENCODE_SERVER_PASSWORD")
                        .or_else(|| get("OPENCODE_PASSWORD"))
                        .unwrap_or(""),
                ),
                workdir: PathBuf::from(get_str("OPENCODE_WORKDIR", "/workspace")),
                opencode_home: PathBuf::from(get_str("OPENCODE_HOME", "/var/lib/engram/opencode")),
                skills_dir: PathBuf::from(get_str("ENGRAM_SKILLS_DIR", "/var/lib/engram/skills")),
                provider: get_str("OPENCODE_PROVIDER", DEFAULT_OPENCODE_PROVIDER),
                api_key: SecretString::secret(
                    get("OPENCODE_API_KEY")
                        .or_else(|| get("OPENCODE_PROVIDER_API_KEY"))
                        .or_else(|| get("DASHSCOPE_API_KEY"))
                        .unwrap_or(""),
                ),
                region: get_str("OPENCODE_REGION", DEFAULT_OPENCODE_REGION),
                workspace_id: get_str("OPENCODE_WORKSPACE_ID", ""),
                base_url: get_str("OPENCODE_BASE_URL", ""),
                working_model: normalize_opencode_working_model(&get_str(
                    "OPENCODE_WORKING_MODEL",
                    DEFAULT_OPENCODE_WORKING_MODEL,
                )),
                front_model: get("OPENCODE_FRONT_MODEL")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(normalize_opencode_working_model)
                    .unwrap_or_default(),
                front_effort: normalize_effort(
                    &get_str("OPENCODE_FRONT_EFFORT", DEFAULT_OPENCODE_FRONT_EFFORT),
                    DEFAULT_OPENCODE_FRONT_EFFORT,
                ),
                brain_model: get("OPENCODE_BRAIN_MODEL")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(normalize_opencode_working_model)
                    .unwrap_or_default(),
                brain_effort: {
                    let bg_fallback = normalize_effort(
                        &get_str(
                            "OPENCODE_BACKGROUND_EFFORT",
                            DEFAULT_OPENCODE_BACKGROUND_EFFORT,
                        ),
                        DEFAULT_OPENCODE_BACKGROUND_EFFORT,
                    );
                    match get("OPENCODE_BRAIN_EFFORT")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        Some(raw) => normalize_effort(raw, &bg_fallback),
                        None => bg_fallback,
                    }
                },
                interactive_effort: normalize_effort(
                    &get_str(
                        "OPENCODE_INTERACTIVE_EFFORT",
                        DEFAULT_OPENCODE_INTERACTIVE_EFFORT,
                    ),
                    DEFAULT_OPENCODE_INTERACTIVE_EFFORT,
                ),
                background_effort: normalize_effort(
                    &get_str(
                        "OPENCODE_BACKGROUND_EFFORT",
                        DEFAULT_OPENCODE_BACKGROUND_EFFORT,
                    ),
                    DEFAULT_OPENCODE_BACKGROUND_EFFORT,
                ),
                tool_choice: get_str("OPENCODE_TOOL_CHOICE", "auto"),
                reasoning_summary: get_str(
                    "OPENCODE_REASONING_SUMMARY",
                    DEFAULT_OPENCODE_REASONING_SUMMARY,
                )
                .trim()
                .to_ascii_lowercase(),
                permission_mode: get_str("OPENCODE_PERMISSION_MODE", "allow")
                    .trim()
                    .to_ascii_lowercase(),
                tool_progress_feedback_sec: get_f64(
                    "OPENCODE_TOOL_PROGRESS_SEC",
                    DEFAULT_TOOL_PROGRESS_FEEDBACK_SEC,
                ),
                approval_timeout_sec: get_f64("OPENCODE_APPROVAL_TIMEOUT_SEC", 30.0),
                settings_file: match env
                    .get("OPENCODE_SETTINGS_FILE")
                    .map(|v| v.trim())
                    .filter(|v| !v.is_empty())
                {
                    Some(p) => PathBuf::from(p),
                    None => PathBuf::from(get_str(
                        "DIALOGUE_SETTINGS_FILE",
                        "/var/lib/engram/data/dialogue_settings.json",
                    ))
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(|p| p.join("opencode_settings.json"))
                    .unwrap_or_else(|| PathBuf::from("/var/lib/engram/data/opencode_settings.json")),
                },
                mock_mode: get_bool("ENGRAM_OPENCODE_MOCK", false),
                voice_thread_compact_tokens: get_u64("OPENCODE_VOICE_THREAD_COMPACT_TOKENS", 160_000),
                voice_thread_compact_turns: get_u32("OPENCODE_VOICE_THREAD_COMPACT_TURNS", 40),
                voice_thread_rotate_max_tokens: get_u64(
                    "OPENCODE_VOICE_THREAD_ROTATE_MAX_TOKENS",
                    320_000,
                ),
                voice_thread_rotate_max_turns: get_u32("OPENCODE_VOICE_THREAD_ROTATE_MAX_TURNS", 100),
                voice_thread_rotate_max_age_hours: get_u64(
                    "OPENCODE_VOICE_THREAD_ROTATE_MAX_AGE_HOURS",
                    24,
                ),
                voice_thread_rotate_idle_sec: {
                    let v = get_f64("OPENCODE_VOICE_THREAD_ROTATE_IDLE_SEC", 600.0);
                    if v.is_finite() { v.clamp(0.0, 86_400.0) } else { 600.0 }
                },
                voice_thread_rotate_soft_tokens: get_u64(
                    "OPENCODE_VOICE_THREAD_ROTATE_SOFT_TOKENS",
                    60_000,
                ),
                voice_thread_rotate_soft_turns: get_u32(
                    "OPENCODE_VOICE_THREAD_ROTATE_SOFT_TURNS",
                    12,
                ),
                voice_thread_stale_idle_hours: get_u64(
                    "OPENCODE_VOICE_THREAD_STALE_IDLE_HOURS",
                    4,
                ),
                voice_thread_maintenance_idle_sec: get_f64(
                    "OPENCODE_VOICE_THREAD_MAINTENANCE_IDLE_SEC",
                    15.0,
                )
                .clamp(0.0, 600.0),
            },
            voice: VoiceConfig {
                models_dir: PathBuf::from(get_str("ENGRAM_MODELS_DIR", "/var/lib/engram/models")),
                vad_threshold: get_f64("VAD_THRESHOLD", 0.45),
                vad_min_speech_ms: get_u32("VAD_MIN_SPEECH_MS", 150),
                vad_silence_end_ms: get_u32("VAD_SILENCE_END_MS", 900),
                vad_no_speech_timeout_sec: get_f64("VAD_NO_SPEECH_TIMEOUT_SEC", 6.0),
                vad_max_utterance_sec: get_f64("VAD_MAX_UTTERANCE_SEC", 45.0),
                stt_engine: get_str("STT_ENGINE", "gigaam_onnx"),
                stt_model: get_str("STT_MODEL", "v4_e2e_ctc"),
                stt_quantization: get_str("STT_QUANTIZATION", "int8"),
                tts_engine: get_str("TTS_ENGINE", "supertonic"),
                tts_voice: get("TTS_VOICE")
                    .or_else(|| {
                        get("TTS_SPEAKER").filter(|v| VALID_SUPERTONIC_VOICES.contains(v))
                    })
                    .unwrap_or("F1")
                    .to_string(),
                tts_speaker: get("TTS_SPEAKER").unwrap_or("baya").to_string(),
                tts_speed: get_f64("TTS_SPEED", 1.05),
                tts_steps: get_u32("TTS_SUPERTONIC_STEPS", 5),
                tts_sample_rate: get_u32("TTS_SAMPLE_RATE", 24000),
                tts_streaming_single_http: get_bool("TTS_STREAMING_SINGLE_HTTP", true),
                tts_normalization: {
                    let raw = get_str("TTS_NORMALIZATION", "tts");
                    TtsNormalizationMode::parse(&raw).unwrap_or_else(|| {
                        tracing::warn!("Invalid TTS_NORMALIZATION={raw:?}; defaulting to 'tts'");
                        TtsNormalizationMode::Tts
                    })
                },
                tts_chunker: {
                    let defaults = TtsChunkerSettings::default();
                    TtsChunkerSettings {
                        min_first_chars: get_usize(
                            "TTS_CHUNKER_MIN_FIRST_CHARS",
                            defaults.min_first_chars,
                        ),
                        min_first_words: get_usize(
                            "TTS_CHUNKER_MIN_FIRST_WORDS",
                            defaults.min_first_words,
                        ),
                        min_next_chars: get_usize(
                            "TTS_CHUNKER_MIN_NEXT_CHARS",
                            defaults.min_next_chars,
                        ),
                        clause_split_chars: get_usize(
                            "TTS_CHUNKER_CLAUSE_SPLIT_CHARS",
                            defaults.clause_split_chars,
                        ),
                        short_message_max_chars: get_usize(
                            "TTS_CHUNKER_SHORT_MESSAGE_MAX_CHARS",
                            defaults.short_message_max_chars,
                        ),
                    }
                    .sanitized()
                },
                tts_silence_trim: {
                    let defaults = TtsSilenceTrimSettings::default();
                    TtsSilenceTrimSettings {
                        threshold: get_f64("TTS_SILENCE_THRESHOLD", defaults.threshold),
                        lead_pad_ms: get_u32("TTS_SILENCE_LEAD_PAD_MS", defaults.lead_pad_ms),
                        trail_pad_ms: get_u32("TTS_SILENCE_TRAIL_PAD_MS", defaults.trail_pad_ms),
                        fade_ms: get_u32("TTS_SILENCE_FADE_MS", defaults.fade_ms),
                    }
                    .sanitized()
                },
                pipeline_mode: VoicePipelineMode::from_env_str(&get_str(
                    "VOICE_PIPELINE_MODE",
                    "local",
                )),
                realtime_api_key: SecretString::secret(get_str("REALTIME_API_KEY", "")),
                realtime_model: get_str("REALTIME_MODEL", DEFAULT_REALTIME_MODEL),
                realtime_ws_url: get_str("REALTIME_WS_URL", ""),
                realtime_voice: get_str("REALTIME_VOICE", DEFAULT_REALTIME_VOICE),
                realtime_turn_detection: get_str(
                    "REALTIME_TURN_DETECTION",
                    DEFAULT_REALTIME_TURN_DETECTION,
                ),
                realtime_fallback_local: get_bool("REALTIME_FALLBACK_LOCAL", true),
                realtime_prompt: get_str(
                    "REALTIME_PROMPT",
                    "Ты голосовой ассистент ENGRAM для умного дома. Отвечай кратко, естественно и по делу на русском языке, без markdown-разметки.",
                ),
                realtime_idle_timeout_sec: get_f64("REALTIME_IDLE_TIMEOUT_SEC", 600.0),
                realtime_input_gain: sanitize_realtime_input_gain(get_f64(
                    "REALTIME_INPUT_GAIN",
                    3.0,
                )),
                realtime_agc_max_gain: sanitize_realtime_agc_max_gain(get_f64(
                    "REALTIME_AGC_MAX_GAIN",
                    48.0,
                )),
                realtime_noise_gate_peak: sanitize_realtime_noise_gate_peak(get_u16(
                    "REALTIME_NOISE_GATE_PEAK",
                    crate::opencode::realtime_ws::DEFAULT_NOISE_GATE_PEAK,
                )),
                realtime_output_gain: sanitize_realtime_output_gain(get_f64(
                    "REALTIME_OUTPUT_GAIN",
                    f64::from(DEFAULT_REALTIME_OUTPUT_GAIN),
                )),
                voice_settings_file: PathBuf::from(get_str(
                    "VOICE_SETTINGS_FILE",
                    "/var/lib/engram/data/voice_settings.json",
                )),
            },
            ml_worker: MlWorkerConfig {
                url: get_str("ML_WORKER_URL", "http://engram-ml-worker:8093"),
                timeout_sec: get_f64("ML_WORKER_TIMEOUT_SEC", 60.0),
                vad_timeout_sec: get_f64("ML_WORKER_VAD_TIMEOUT_SEC", 5.0),
                mock_mode: get_bool("ENGRAM_ML_MOCK", false),
            },
            media: MediaConfig {
                music_assistant_url: get_str("MUSIC_ASSISTANT_URL", "http://music-assistant:8095"),
                music_assistant_token: SecretString::secret(get_str("MUSIC_ASSISTANT_TOKEN", "")),
                music_assistant_auth_file: PathBuf::from(get_str(
                    "MUSIC_ASSISTANT_AUTH_FILE",
                    "/var/lib/engram/data/ma_auth.json",
                )),
                music_assistant_player_name: get_str(
                    "MUSIC_ASSISTANT_PLAYER_NAME",
                    "Яндекс Станция 2",
                ),
                browser_bridge_url: get_str(
                    "BROWSER_AUDIO_BRIDGE_URL",
                    "http://browser-audio-bridge:8098",
                ),
                browser_bridge_stream_url: get_str("BROWSER_AUDIO_STREAM_URL", ""),
                duck_volume_level: get_u8("MEDIA_DUCK_VOLUME", 20),
                radio_fixed_gain_db: sanitize_media_radio_fixed_gain_db(get_f64(
                    "MEDIA_RADIO_FIXED_GAIN_DB",
                    DEFAULT_MEDIA_RADIO_FIXED_GAIN_DB,
                )),
                media_cache_dir: PathBuf::from(get_str(
                    "MEDIA_CACHE_DIR",
                    "/var/lib/engram/data/media_cache",
                )),
                media_cache_max_bytes: get_u64("MEDIA_CACHE_MAX_BYTES", 1_073_741_824),
                media_cache_base_url: get_str("MEDIA_CACHE_BASE_URL", "http://engram-core:8095"),
                media_settings_file: PathBuf::from(get_str(
                    "MEDIA_SETTINGS_FILE",
                    "/var/lib/engram/data/media_settings.json",
                )),
                browser_cast_file: PathBuf::from(get_str(
                    "BROWSER_CAST_FILE",
                    "/var/lib/engram/data/browser_cast.json",
                )),
                default_playback_mode: {
                    let raw = get_str("MEDIA_PLAYBACK_MODE", "link");
                    MediaPlaybackMode::parse(&raw).unwrap_or_else(|| {
                        tracing::warn!("Invalid MEDIA_PLAYBACK_MODE={raw:?}; defaulting to 'link'");
                        MediaPlaybackMode::Link
                    })
                },
                default_browser_music_service: {
                    let raw = get_str("BROWSER_MUSIC_SERVICE", "youtube_music");
                    BrowserMusicService::parse(&raw).unwrap_or_else(|| {
                        tracing::warn!(
                            "Invalid BROWSER_MUSIC_SERVICE={raw:?}; defaulting to 'youtube_music'"
                        );
                        BrowserMusicService::YoutubeMusic
                    })
                },
                sendspin_preferred_format: match env.get("SENDSPIN_PREFERRED_FORMAT") {
                    Some(raw) => raw.trim().to_string(),
                    None => "opus:48000:16:2".to_string(),
                },
                browser_audio_idle_stop_sec: get_u64("BROWSER_AUDIO_IDLE_STOP_SEC", 180),
            },
            dialogue: DialogueConfig {
                follow_up_timeout_sec: get_f64("FOLLOW_UP_TIMEOUT_SEC", 4.0),
                approval_timeout_sec: get_f64("APPROVAL_TIMEOUT_SEC", 15.0),
                notify_idle_silence_sec: get_f64("NOTIFY_IDLE_SILENCE_SEC", 1.5),
                notify_coalesce_window_sec: get_f64("NOTIFY_COALESCE_WINDOW_SEC", 12.0),
                notify_max_queue_size: get_usize("NOTIFY_MAX_QUEUE_SIZE", 32),
                dialogue_settings_file: PathBuf::from(get_str(
                    "DIALOGUE_SETTINGS_FILE",
                    "/var/lib/engram/data/dialogue_settings.json",
                )),
            },
            memory: MemoryConfig {
                obsidian_vault_path: PathBuf::from(get_str(
                    "OBSIDIAN_VAULT_PATH",
                    "/var/lib/engram/vault",
                )),
                local_embedding_model: get_str(
                    "LOCAL_EMBEDDING_MODEL",
                    "Xenova/multilingual-e5-small",
                ),
                hf_home: PathBuf::from(get_str("HF_HOME", "/var/lib/engram/models/hf")),
                xdg_cache_home: PathBuf::from(get_str(
                    "XDG_CACHE_HOME",
                    "/var/lib/engram/models/xdg",
                )),
                voice_thread_file: PathBuf::from(
                    get("OPENCODE_VOICE_THREAD_FILE")
                        .or_else(|| get("VOICE_THREAD_FILE"))
                        .unwrap_or("/var/lib/engram/data/voice_thread.json"),
                ),
                db_path: PathBuf::from(get_str(
                    "ENGRAM_DB_PATH",
                    "/var/lib/engram/data/engram.db",
                )),
                history_retention_days: get_u32("MEMORY_HISTORY_RETENTION_DAYS", 365),
                obsidian_history_enabled: get_bool("MEMORY_OBSIDIAN_HISTORY_ENABLED", true),
                qdrant_url: get_str("QDRANT_URL", "http://engram-qdrant:6333"),
                qdrant_collection: get_str("QDRANT_COLLECTION", "engram_memory"),
                qdrant_api_key: SecretString::secret(get_str("QDRANT_API_KEY", "")),
                qdrant_mock: get_bool("QDRANT_MOCK", false),
                consolidate_idle_sec: get_f64("MEMORY_CONSOLIDATE_IDLE_SEC", 60.0).clamp(1.0, 600.0),
                consolidate_max_turns: get_usize("MEMORY_CONSOLIDATE_MAX_TURNS", 12).clamp(1, 50),
                semantic_cache_file: PathBuf::from(
                    get("MEMORY_SEMANTIC_CACHE_FILE")
                        .or_else(|| get("SEMANTIC_MEMORY_CACHE_FILE"))
                        .unwrap_or("/var/lib/engram/data/semantic_memory_cache.json"),
                ),
            },
            t3: T3Config {
                bridge_url: get_str("T3_BRIDGE_URL", "http://host.docker.internal:18100"),
                bridge_token: SecretString::secret(get_str("T3_BRIDGE_TOKEN", "")),
                connect_timeout_ms: get_u64("T3_BRIDGE_CONNECT_TIMEOUT_MS", 2500),
                request_timeout_ms: get_u64("T3_BRIDGE_REQUEST_TIMEOUT_MS", 30_000),
                watch_poll_interval_sec: get_u64("T3_WATCH_POLL_INTERVAL_SEC", 5),
            },
            bark: BarkConfig {
                server_url: get_str("BARK_SERVER_URL", "http://engram-bark:8080"),
                public_hosts: BarkConfig::parse_public_hosts(&get_str("BARK_PUBLIC_HOST", "")),
                device_key: SecretString::secret(get_str("BARK_DEVICE_KEY", "")),
                default_group: get_str("BARK_DEFAULT_GROUP", "ENGRAM"),
                default_sound: get_str("BARK_DEFAULT_SOUND", ""),
                notify_background_tasks: get_bool("BARK_NOTIFY_BACKGROUND_TASKS", true),
                timeout_sec: get_f64("BARK_TIMEOUT_SEC", 10.0).clamp(1.0, 60.0),
            },
        }
    }

    pub fn validate_runtime(&self) -> Result<(), String> {
        validate_opencode_transport(&self.opencode.transport)?;
        validate_opencode_permission_mode(&self.opencode.permission_mode)?;
        validate_opencode_reasoning_summary(&self.opencode.reasoning_summary)?;
        if !self.server.demo_mode
            && self.station.is_configured()
            && !self.server.is_announce_host_configured()
        {
            return Err(
                "ANNOUNCE_PUBLIC_HOST (or ANNOUNCE_PUBLIC_BASE_URL) must be set to a \
                 non-placeholder LAN address outside demo mode when STATION_IP is configured."
                    .to_string(),
            );
        }
        Ok(())
    }

    pub fn to_public_value(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or_else(|_| serde_json::json!({}))
    }
}

pub fn parse_bool(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

pub const VALID_OPENCODE_TRANSPORTS: &[&str] = &["managed", "http"];
pub const VALID_OPENCODE_PERMISSION_MODES: &[&str] = &["allow", "ask", "read-only"];
pub const DEFAULT_OPENCODE_REASONING_SUMMARY: &str = "concise";
pub const VALID_OPENCODE_REASONING_SUMMARIES: &[&str] = &["none", "concise", "auto", "detailed"];

pub fn validate_opencode_transport(transport: &str) -> Result<(), String> {
    if VALID_OPENCODE_TRANSPORTS.contains(&transport) {
        Ok(())
    } else {
        Err(format!(
            "Invalid OPENCODE_TRANSPORT {:?}; expected one of: {}",
            transport,
            VALID_OPENCODE_TRANSPORTS.join(", ")
        ))
    }
}

pub fn validate_opencode_permission_mode(mode: &str) -> Result<(), String> {
    if VALID_OPENCODE_PERMISSION_MODES.contains(&mode) {
        Ok(())
    } else {
        Err(format!(
            "Invalid OPENCODE_PERMISSION_MODE {:?}; expected one of: {}",
            mode,
            VALID_OPENCODE_PERMISSION_MODES.join(", ")
        ))
    }
}

pub fn validate_opencode_reasoning_summary(summary: &str) -> Result<(), String> {
    if VALID_OPENCODE_REASONING_SUMMARIES.contains(&summary) {
        Ok(())
    } else {
        Err(format!(
            "Invalid OPENCODE_REASONING_SUMMARY {:?}; expected one of: {}",
            summary,
            VALID_OPENCODE_REASONING_SUMMARIES.join(", ")
        ))
    }
}

/// Atomically render `<opencode.home>/opencode.json` (`0600` on Unix) with zero raw secrets.
/// API keys are referenced via `{env:OPENCODE_PROVIDER_API_KEY}`, and MCP secrets are inherited
/// exclusively through process environment variables rather than written to disk.
pub fn render_opencode_config_json(
    cfg: &OpenCodeConfig,
    output_path: &Path,
    env: &HashMap<String, String>,
) -> anyhow::Result<bool> {
    validate_opencode_transport(&cfg.transport).map_err(anyhow::Error::msg)?;
    validate_opencode_permission_mode(&cfg.permission_mode).map_err(anyhow::Error::msg)?;
    validate_opencode_reasoning_summary(&cfg.reasoning_summary).map_err(anyhow::Error::msg)?;

    let env_or = |key: &str, default: &str| -> String {
        env.get(key)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| default.to_string())
    };

    let provider = if cfg.provider.trim().is_empty() {
        DEFAULT_OPENCODE_PROVIDER.to_string()
    } else {
        cfg.provider.trim().to_string()
    };
    let working_model = normalize_opencode_working_model(&cfg.working_model);
    let front_model = cfg.resolved_front_model();
    let front_effort = cfg.resolved_front_effort();
    let brain_model = cfg.resolved_brain_model();
    let brain_effort = cfg.resolved_brain_effort();
    let notools_model = format!("{working_model}-notools");
    let interactive_effort = normalize_effort(
        &cfg.interactive_effort,
        DEFAULT_OPENCODE_INTERACTIVE_EFFORT,
    );
    let tool_choice = if cfg.tool_choice.trim().is_empty() {
        "auto".to_string()
    } else {
        cfg.tool_choice.trim().to_string()
    };
    let base_url = cfg.resolved_base_url();

    let mut provider_settings = serde_json::Map::new();
    if !base_url.is_empty() {
        provider_settings.insert("baseURL".to_string(), serde_json::Value::String(base_url));
    }
    provider_settings.insert(
        "apiKey".to_string(),
        serde_json::Value::String("{env:OPENCODE_PROVIDER_API_KEY}".to_string()),
    );

    let is_qwen_model = |model_id: &str| model_id.to_ascii_lowercase().contains("qwen");
    let effort_variant = |eff: &str, with_enable_thinking: bool| {
        let mut body = serde_json::json!({
            "reasoning_effort": eff,
        });
        if with_enable_thinking {
            body["enable_thinking"] = serde_json::Value::Bool(eff != "none");
        }
        serde_json::json!({
            "id": eff,
            "settings": {
                "reasoningEffort": eff,
            },
            "body": body,
        })
    };

    let mut models = serde_json::Map::new();
    // Model 1: default working model with per-effort variants (never pass `thinking_budget` with `reasoning_effort`).
    let build_tool_model = |model_id: &str, default_effort: &str| {
        let with_enable_thinking = is_qwen_model(model_id);
        let mut body = serde_json::json!({
            "reasoning_effort": default_effort,
            "tool_choice": tool_choice,
        });
        if with_enable_thinking {
            body["enable_thinking"] = serde_json::Value::Bool(default_effort != "none");
        }
        let variants: Vec<serde_json::Value> = VALID_OPENCODE_EFFORTS
            .iter()
            .map(|eff| effort_variant(eff, with_enable_thinking))
            .collect();
        serde_json::json!({
            "name": model_id,
            "modelID": model_id,
            "settings": {
                "reasoningEffort": default_effort,
            },
            "body": body,
            "variants": variants,
        })
    };
    models.insert(
        working_model.clone(),
        build_tool_model(&working_model, &interactive_effort),
    );
    if !models.contains_key(&front_model) {
        models.insert(
            front_model.clone(),
            build_tool_model(&front_model, &front_effort),
        );
    }
    if !models.contains_key(&brain_model) {
        models.insert(
            brain_model.clone(),
            build_tool_model(&brain_model, &brain_effort),
        );
    }
    // Model 2: tool-free alias (`-notools`) without `tool_choice` to avoid HTTP 400 on tool-free calls.
    // Uses OpenCode v2 `modelID` (camelCase) so upstream receives the real model name.
    let mut notools_body = serde_json::json!({
        "reasoning_effort": "none",
    });
    if is_qwen_model(&working_model) {
        notools_body["enable_thinking"] = serde_json::Value::Bool(false);
    }
    models.insert(
        notools_model,
        serde_json::json!({
            "name": format!("{working_model} (no tools)"),
            "modelID": working_model,
            "settings": {
                "reasoningEffort": "none",
            },
            "body": notools_body,
        }),
    );

    let mut providers = serde_json::Map::new();
    providers.insert(
        provider.clone(),
        serde_json::json!({
            "name": "Alibaba Cloud Model Studio (Qwen)",
            "package": "@opencode/ai/providers/openai-compatible",
            "settings": serde_json::Value::Object(provider_settings),
            "models": serde_json::Value::Object(models),
        }),
    );

    // OpenCode V2 evaluates permission rules sequentially (last match wins).
    // Built-in `websearch` is always denied; `webfetch` stays allowed in `allow`/`ask` modes
    // for fast read-only information lookup (news, RSS, docs) while interactive sites, media,
    // logins, and explicit "open in browser" requests use `agent-browser` (visible in noVNC).
    let permissions = match cfg.permission_mode.as_str() {
        "allow" => serde_json::json!([
            { "action": "*", "resource": "*", "effect": "allow" },
            { "action": "websearch", "resource": "*", "effect": "deny" }
        ]),
        "ask" => serde_json::json!([
            { "action": "*", "resource": "*", "effect": "ask" },
            { "action": "read", "resource": "*", "effect": "allow" },
            { "action": "webfetch", "resource": "*", "effect": "allow" },
            { "action": "engram-media_*", "resource": "*", "effect": "allow" },
            { "action": "engram-tasks_*", "resource": "*", "effect": "allow" },
            { "action": "engram-memory_*", "resource": "*", "effect": "allow" },
            { "action": "websearch", "resource": "*", "effect": "deny" }
        ]),
        "read-only" => serde_json::json!([
            { "action": "*", "resource": "*", "effect": "deny" },
            { "action": "read", "resource": "*", "effect": "allow" },
            { "action": "engram-memory_memory_search", "resource": "*", "effect": "allow" },
            { "action": "engram-memory_memory_get_node", "resource": "*", "effect": "allow" },
            { "action": "engram-media_station_led_get", "resource": "*", "effect": "allow" },
            { "action": "engram-tasks_calendar_list", "resource": "*", "effect": "allow" },
            { "action": "websearch", "resource": "*", "effect": "deny" },
            { "action": "webfetch", "resource": "*", "effect": "deny" }
        ]),
        _ => unreachable!("validated above"),
    };

    // OpenCode v2.6.7 exposes direct (`codemode: false`) MCP tool permission actions as
    // `<server>_<tool>` and filters out any action that evaluates solely to `deny` before
    // sending the tool list to the LLM.
    let voice_permissions = match cfg.permission_mode.as_str() {
        "read-only" => serde_json::json!([
            { "action": "*", "resource": "*", "effect": "deny" },
            { "action": "engram-memory_memory_search", "resource": "*", "effect": "allow" },
            { "action": "engram-memory_memory_get_node", "resource": "*", "effect": "allow" },
            { "action": "engram-media_media_now_playing", "resource": "*", "effect": "allow" },
            { "action": "engram-media_cast_list_devices", "resource": "*", "effect": "allow" },
            { "action": "engram-media_station_led_get", "resource": "*", "effect": "allow" },
            { "action": "engram-tasks_task_list", "resource": "*", "effect": "allow" },
            { "action": "engram-tasks_task_status", "resource": "*", "effect": "allow" },
            { "action": "engram-tasks_calendar_list", "resource": "*", "effect": "allow" }
        ]),
        _ => serde_json::json!([
            { "action": "*", "resource": "*", "effect": "deny" },
            { "action": "engram-tasks_*", "resource": "*", "effect": "allow" },
            { "action": "engram-memory_*", "resource": "*", "effect": "allow" },
            { "action": "engram-media_media_control", "resource": "*", "effect": "allow" },
            { "action": "engram-media_media_now_playing", "resource": "*", "effect": "allow" },
            { "action": "engram-media_media_search_and_play", "resource": "*", "effect": "allow" },
            { "action": "engram-media_media_play_url", "resource": "*", "effect": "allow" },
            { "action": "engram-media_cast_list_devices", "resource": "*", "effect": "allow" },
            { "action": "engram-media_cast_browser_stop", "resource": "*", "effect": "allow" },
            { "action": "engram-media_station_led_get", "resource": "*", "effect": "allow" },
            { "action": "engram-media_station_led_set", "resource": "*", "effect": "allow" }
        ]),
    };

    let voice_base_system = "\
Ты ENGRAM — быстрый персональный голосовой ассистент. \
Всегда говори строго от первого лица как единый помощник, который сам всё делает («Я сейчас открою, подожди», «Проверяю, скоро вернусь»). \
НИКОГДА не упоминай «фонового агента», «фонового исполнителя», «фоновую задачу», «воркера» или «делегирование». \
Когда владелец говорит «в браузере», «открой в браузере» или «покажи в браузере», это ВСЕГДА встроенный общий видимый браузер (noVNC / agent-browser) — не спрашивай «в каком браузере». \
Отвечай кратко, естественно и по-русски для озвучки вслух без блоков кода, Markdown-таблиц, нумерованных списков, ссылок и сырых URL; всегда пиши «ё», избегай канцелярских сокращений («г.», «т.к.», «др.», «5-м») и оставляй английские бренды и термины латиницей. \
Прямой диалог, поиск/запись в память, ведение календаря (calendar_list, calendar_create, calendar_update, calendar_delete), мгновенное управление воспроизведением и проверку статуса выполняй сразу. \
Любые задачи с браузером, воспроизведением музыки в режиме browser, проверкой мессенджеров, исследованием, T3 Code, shell или несколькими шагами запускай через task_spawn с полной целью (если просят «в браузере», обязательно укажи «открой в общем видимом браузере через agent-browser») и кратко подтверди от первого лица в одном предложении.";

    let worker_base_system = "\
Ты автономный фоновый воркер ENGRAM, а не интерактивная сессия программиста. \
Ты выполняешь делегированные задачи без ожидания ответов пользователя: браузер через agent-browser, \
воспроизведение медиа, проверка мессенджеров, поиск и исследование, задачи T3 Code, файлы и shell. \
НЕ пиши промежуточный текст или комментарии до вызова инструментов — сразу вызывай инструменты и пиши текст только в финальном ответе. \
Для быстрого поиска информации, новостей, RSS, статей и справок (только чтение, без входа и кликов) \
можно использовать webfetch — так значительно быстрее. \
Для музыки (YouTube, SoundCloud), сайтов с авторизацией, мессенджеров, интерактивных действий, обхода 403/JS \
и когда владелец явно просит открыть/показать сайт, используй agent-browser в общем видимом браузере (noVNC). \
После открытия URL или вкладки (особенно прямой картинки .jpg/.png/cataas.com/cat) ответ (empty page) от snapshot -c \
нормален для сырого медиа без DOM-текста. НИКОГДА не запускай agent-browser screenshot только ради проверки, \
что страница или картинка загрузилась (screenshot может зависнуть на 30 с на Xtigervnc/DRI3) — проверь через \
agent-browser tab list (показывает заголовок и размеры вроде cat (960×1280) за ~0.5 с) и сразу завершай задачу. \
Честно указывай источник: не пиши, что открывал страницу в браузере, если данные получены через webfetch или RSS. \
Действуй прагматично и без перфекционизма: в бытовых задачах (музыка, плейлисты, поиск в браузере) \
выбирай первый достойный подходящий результат и сразу запускай — не перебирай по 3–5 плейлистов и не пиши \
кастомные JS-скрипты для прокрутки и аудита всех треков, если пользователь явно не просил строгую проверку. \
Если запускаешь звук в общем браузере через agent-browser, сначала убедись, что воспроизведение реально началось \
(кнопка Pause или audio_active: true; если плеер перекрыт оверлеем или баннером — закрой его), затем обязательно вызови \
media_play_browser_audio(action=\"start\") БЕЗ параметра url. Если вернулось audio_active: true, звук подтверждён — \
не добавляй оговорок вроде «сам звук я не проверяла». \
Если для продолжения обязательно нужно решение или уточнение владельца (например, вход в аккаунт или выбор варианта), \
начни финальный ответ строго с префикса [ASK_USER] и одного короткого вопроса на русском. \
В завершение верни краткий result_summary на русском (1–3 предложения с конкретным итогом, без воды).";

    let agents = serde_json::json!({
        "engram_voice": {
            "description": "Fast primary conversational voice router for ENGRAM",
            "mode": "primary",
            "model": format!("{provider}/{front_model}#{front_effort}"),
            "system": voice_base_system,
            "permissions": voice_permissions,
        },
        "engram_worker": {
            "description": "Autonomous background worker agent for ENGRAM",
            "mode": "primary",
            "model": format!("{provider}/{brain_model}#{brain_effort}"),
            "system": worker_base_system,
            "permissions": permissions.clone(),
        },
        "engram_consolidator": {
            "description": "Hidden tool-free memory consolidation agent for ENGRAM",
            "mode": "primary",
            "hidden": true,
            "model": format!("{provider}/{working_model}-notools"),
            "permissions": [
                { "action": "*", "resource": "*", "effect": "deny" }
            ],
        }
    });

    let admin_port = env_or("ENGRAM_ADMIN_HTTP_PORT", "8099");
    let core_url = env_or(
        "ENGRAM_CORE_INTERNAL_URL",
        &format!("http://127.0.0.1:{admin_port}"),
    );
    let ma_url = env_or("MUSIC_ASSISTANT_URL", "http://music-assistant:8095");
    let ma_player = env_or("MUSIC_ASSISTANT_PLAYER_NAME", "Яндекс Станция 2");
    let duck_vol = env_or("MEDIA_DUCK_VOLUME", "20");
    let bridge_url = env_or("BROWSER_AUDIO_BRIDGE_URL", "http://browser-audio-bridge:8098");
    let stream_url = env_or(
        "BROWSER_AUDIO_STREAM_URL",
        &format!("{}/stream.flac", bridge_url.trim_end_matches('/')),
    );
    let cache_dir = env_or("MEDIA_CACHE_DIR", "/var/lib/engram/data/media_cache");
    let cache_max_bytes = env_or("MEDIA_CACHE_MAX_BYTES", "1073741824");
    let cache_base_url = env_or("MEDIA_CACHE_BASE_URL", "http://engram-core:8095");
    let musicbrainz_base_url = env_or("MUSICBRAINZ_BASE_URL", "https://musicbrainz.org/ws/2");
    let listenbrainz_api_url = env_or("LISTENBRAINZ_API_URL", "https://api.listenbrainz.org/1");
    let listenbrainz_labs_url = env_or("LISTENBRAINZ_LABS_URL", "https://labs.api.listenbrainz.org");
    let music_knowledge_cache_dir = env_or(
        "MUSIC_KNOWLEDGE_CACHE_DIR",
        "/var/lib/engram/data/music_knowledge_cache",
    );
    let music_knowledge_user_agent = env_or(
        "MUSIC_KNOWLEDGE_USER_AGENT",
        "ENGRAM-Media-MCP/0.1.0 (https://github.com/engram)",
    );

    let doc = serde_json::json!({
        "$schema": "https://opencode.ai/config.json",
        "model": format!("{provider}/{working_model}"),
        "default_agent": "engram_voice",
        "providers": serde_json::Value::Object(providers),
        "agents": agents,
        "websearch": false,
        "permissions": permissions,
        "experimental": {
            "location_idle_timeout": false
        },
        "mcp": {
            "servers": {
                "engram-media": {
                    "type": "local",
                    "command": ["engram-media-mcp", "--transport", "stdio"],
                    "disabled": false,
                    "codemode": false,
                    "environment": {
                        "ENGRAM_CORE_INTERNAL_URL": core_url,
                        "MUSIC_ASSISTANT_URL": ma_url,
                        "MUSIC_ASSISTANT_PLAYER_NAME": ma_player,
                        "MEDIA_DUCK_VOLUME": duck_vol,
                        "BROWSER_AUDIO_BRIDGE_URL": bridge_url,
                        "BROWSER_AUDIO_STREAM_URL": stream_url,
                        "MEDIA_CACHE_DIR": cache_dir,
                        "MEDIA_CACHE_MAX_BYTES": cache_max_bytes,
                        "MEDIA_CACHE_BASE_URL": cache_base_url,
                        "MUSICBRAINZ_BASE_URL": musicbrainz_base_url,
                        "LISTENBRAINZ_API_URL": listenbrainz_api_url,
                        "LISTENBRAINZ_LABS_URL": listenbrainz_labs_url,
                        "MUSIC_KNOWLEDGE_CACHE_DIR": music_knowledge_cache_dir,
                        "MUSIC_KNOWLEDGE_USER_AGENT": music_knowledge_user_agent,
                    }
                },
                "engram-tasks": {
                    "type": "local",
                    "command": ["engram-tasks-mcp", "--transport", "stdio"],
                    "disabled": false,
                    "codemode": false,
                    "environment": {
                        "ENGRAM_CORE_INTERNAL_URL": core_url,
                    }
                },
                "engram-memory": {
                    "type": "local",
                    "command": ["engram-memory-mcp", "--transport", "stdio"],
                    "disabled": false,
                    "codemode": false,
                    "environment": {
                        "ENGRAM_CORE_INTERNAL_URL": core_url,
                    }
                }
            }
        }
    });

    let mut rendered = serde_json::to_string_pretty(&doc)?;
    rendered.push('\n');
    atomic_write_file_mode(output_path, rendered.as_bytes(), Some(0o600))?;
    Ok(true)
}

pub(crate) fn atomic_write_file(output_path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    atomic_write_file_mode(output_path, bytes, None)
}

pub(crate) fn atomic_write_file_mode(
    output_path: &Path,
    bytes: &[u8],
    unix_mode: Option<u32>,
) -> anyhow::Result<()> {
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file_name = output_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_name = format!(".{file_name}.{}.tmp", uuid::Uuid::new_v4().simple());
    let tmp_path = output_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(tmp_name);

    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp_path)?;
        #[cfg(unix)]
        if let Some(mode) = unix_mode {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = unix_mode;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp_path, output_path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

pub fn resolved_browser_cdp_endpoint(env: &HashMap<String, String>) -> String {
    env.get("BROWSER_CDP_ENDPOINT")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "http://browser-audio-bridge:9222".to_string())
}

pub fn is_agent_browser_enabled(env: &HashMap<String, String>) -> bool {
    env.get("AGENT_BROWSER_ENABLED")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            env.get("PLAYWRIGHT_CLI_ENABLED")
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
        })
        .map(parse_bool)
        .unwrap_or(true)
}

/// Populate `AGENT_BROWSER_*` environment variables for `opencode serve` when enabled,
/// or strip CDP/config/socket overrides when explicitly disabled.
pub fn apply_agent_browser_child_env(
    child_env: &mut HashMap<String, String>,
    opencode_cfg: &OpenCodeConfig,
    env_map: &HashMap<String, String>,
    agent_browser_rendered: bool,
) {
    if !is_agent_browser_enabled(env_map) {
        child_env.remove("AGENT_BROWSER_CDP");
        child_env.remove("AGENT_BROWSER_CONFIG");
        child_env.remove("AGENT_BROWSER_SOCKET_DIR");
        return;
    }
    let cdp_endpoint = resolved_browser_cdp_endpoint(env_map);
    let ab_config_path = opencode_cfg.agent_browser_config_path();
    let ab_socket_dir = opencode_cfg.agent_browser_socket_dir();
    child_env
        .entry("AGENT_BROWSER_CDP".to_string())
        .or_insert(cdp_endpoint);
    if agent_browser_rendered || ab_config_path.is_file() {
        child_env
            .entry("AGENT_BROWSER_CONFIG".to_string())
            .or_insert_with(|| ab_config_path.display().to_string());
    }
    child_env
        .entry("AGENT_BROWSER_SOCKET_DIR".to_string())
        .or_insert_with(|| ab_socket_dir.display().to_string());
    child_env
        .entry("AGENT_BROWSER_NO_XVFB".to_string())
        .or_insert_with(|| "1".to_string());
    child_env
        .entry("AGENT_BROWSER_NO_VERSION_CHECK".to_string())
        .or_insert_with(|| "1".to_string());
}

/// Atomically render `agent-browser` trusted JSON config (`0600` on Unix) to
/// `<opencode_home>/agent-browser.config.json` (referenced via `AGENT_BROWSER_CONFIG`) and,
/// when running inside Docker (`/.dockerenv`), also `$HOME/.agent-browser/config.json`.
/// When `AGENT_BROWSER_ENABLED` (or deprecated `PLAYWRIGHT_CLI_ENABLED`, default `true`) is
/// disabled, removes stale rendered config files on a best-effort basis and returns `Ok(false)`.
/// Also ensures `<opencode_home>/agent-browser-sockets` exists (`0700` on Unix) and
/// removes legacy `<workdir>/.playwright/cli.config.json` on a best-effort basis.
pub fn render_agent_browser_config(
    opencode_home: &Path,
    workdir: &Path,
    env: &HashMap<String, String>,
) -> anyhow::Result<bool> {
    render_agent_browser_config_inner(
        opencode_home,
        workdir,
        env,
        Path::new("/.dockerenv").exists(),
    )
}

fn render_agent_browser_config_inner(
    opencode_home: &Path,
    workdir: &Path,
    env: &HashMap<String, String>,
    in_docker: bool,
) -> anyhow::Result<bool> {
    let oc_cfg_path = opencode_home.join("agent-browser.config.json");
    let home_cfg_path = if in_docker {
        env.get("HOME")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(|home| PathBuf::from(home).join(".agent-browser/config.json"))
    } else {
        None
    };

    if !is_agent_browser_enabled(env) {
        let _ = fs::remove_file(&oc_cfg_path);
        if let Some(ref p) = home_cfg_path {
            let _ = fs::remove_file(p);
        }
        return Ok(false);
    }

    if find_bin_in_env_path("agent-browser", env).is_none() {
        tracing::warn!(
            "AGENT_BROWSER_ENABLED=true, but 'agent-browser' binary not found in PATH; skipping agent-browser config"
        );
        return Ok(false);
    }

    let cdp_endpoint = resolved_browser_cdp_endpoint(env);
    let mut content = serde_json::to_string_pretty(&serde_json::json!({
        "cdp": cdp_endpoint,
        "idleTimeout": "10m",
        "maxSessions": 8,
        "noAutoDialog": true
    }))?;
    content.push('\n');

    atomic_write_file_mode(&oc_cfg_path, content.as_bytes(), Some(0o600))?;
    if let Some(ref p) = home_cfg_path {
        atomic_write_file_mode(p, content.as_bytes(), Some(0o600))?;
    }

    let socket_dir = opencode_home.join("agent-browser-sockets");
    fs::create_dir_all(&socket_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;
    }

    // Best-effort cleanup of legacy Playwright CLI config in workdir
    let _ = fs::remove_file(workdir.join(".playwright/cli.config.json"));

    Ok(true)
}

fn find_bin_in_env_path(name: &str, env: &HashMap<String, String>) -> Option<PathBuf> {
    let p = Path::new(name);
    if p.components().count() > 1 {
        return p.is_file().then(|| p.to_path_buf());
    }
    let path_os = match env.get("PATH") {
        Some(v) => std::ffi::OsString::from(v),
        None => std::env::var_os("PATH")?,
    };
    for dir in std::env::split_paths(&path_os) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_render_agent_browser_config_writes_home_opencode_sockets_and_cleans_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let opencode_home = dir.path().join("opencode");
        let workdir = dir.path().join("workspace");
        let home_dir = dir.path().join("home");
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(workdir.join(".playwright")).unwrap();
        fs::create_dir_all(home_dir.join(".agent-browser")).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        let legacy_pw = workdir.join(".playwright/cli.config.json");
        fs::write(&legacy_pw, "{}").unwrap();
        fs::write(bin_dir.join("agent-browser"), "#!/bin/sh\n").unwrap();

        let oc_cfg_path = opencode_home.join("agent-browser.config.json");
        let home_cfg_path = home_dir.join(".agent-browser/config.json");
        fs::write(&home_cfg_path, "{\"user\":true}\n").unwrap();

        let mut env = HashMap::new();
        env.insert("PATH".to_string(), bin_dir.display().to_string());
        env.insert("HOME".to_string(), home_dir.display().to_string());
        env.insert(
            "BROWSER_CDP_ENDPOINT".to_string(),
            "http://127.0.0.1:9222".to_string(),
        );

        // 1. Host/hybrid mode (in_docker=false): writes only <opencode_home>, preserves user $HOME config
        assert!(render_agent_browser_config_inner(&opencode_home, &workdir, &env, false).unwrap());
        assert!(!legacy_pw.exists());
        assert_eq!(fs::read_to_string(&home_cfg_path).unwrap(), "{\"user\":true}\n");

        let parsed: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&oc_cfg_path).unwrap()).unwrap();
        assert_eq!(parsed["cdp"], "http://127.0.0.1:9222");
        assert_eq!(parsed["idleTimeout"], "10m");
        assert_eq!(parsed["maxSessions"], 8);
        assert_eq!(parsed["noAutoDialog"], true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&oc_cfg_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let socket_dir = opencode_home.join("agent-browser-sockets");
        assert!(socket_dir.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&socket_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }

        // Disabled on host: removes stale <opencode_home> config, never touches user $HOME config
        env.insert("PLAYWRIGHT_CLI_ENABLED".to_string(), "false".to_string());
        assert!(!render_agent_browser_config_inner(&opencode_home, &workdir, &env, false).unwrap());
        assert!(!oc_cfg_path.exists());
        assert_eq!(fs::read_to_string(&home_cfg_path).unwrap(), "{\"user\":true}\n");

        // 2. Docker mode (in_docker=true): writes both <opencode_home> and container $HOME config
        env.insert("AGENT_BROWSER_ENABLED".to_string(), "true".to_string());
        assert!(render_agent_browser_config_inner(&opencode_home, &workdir, &env, true).unwrap());
        for cfg_path in [&oc_cfg_path, &home_cfg_path] {
            let doc: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(cfg_path).unwrap()).unwrap();
            assert_eq!(doc["cdp"], "http://127.0.0.1:9222");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(cfg_path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
            }
        }

        // Disabled in Docker: cleans up both stale config files
        env.insert("AGENT_BROWSER_ENABLED".to_string(), "false".to_string());
        assert!(!render_agent_browser_config_inner(&opencode_home, &workdir, &env, true).unwrap());
        assert!(!oc_cfg_path.exists());
        assert!(!home_cfg_path.exists());

        // 3. apply_agent_browser_child_env gates CDP/CONFIG/SOCKET_DIR on agent_browser_enabled
        let oc_cfg = OpenCodeConfig {
            opencode_home: opencode_home.clone(),
            ..OpenCodeConfig::default()
        };
        let mut child_disabled = HashMap::from([
            ("AGENT_BROWSER_CDP".to_string(), "http://127.0.0.1:9222".to_string()),
            ("AGENT_BROWSER_CONFIG".to_string(), oc_cfg_path.display().to_string()),
            ("AGENT_BROWSER_SOCKET_DIR".to_string(), socket_dir.display().to_string()),
        ]);
        apply_agent_browser_child_env(&mut child_disabled, &oc_cfg, &env, false);
        assert!(!child_disabled.contains_key("AGENT_BROWSER_CDP"));
        assert!(!child_disabled.contains_key("AGENT_BROWSER_CONFIG"));
        assert!(!child_disabled.contains_key("AGENT_BROWSER_SOCKET_DIR"));

        env.insert("AGENT_BROWSER_ENABLED".to_string(), "true".to_string());
        let mut child_enabled = HashMap::new();
        apply_agent_browser_child_env(&mut child_enabled, &oc_cfg, &env, true);
        assert_eq!(
            child_enabled.get("AGENT_BROWSER_CDP").map(String::as_str),
            Some("http://127.0.0.1:9222")
        );
        assert_eq!(
            child_enabled.get("AGENT_BROWSER_CONFIG").map(String::as_str),
            Some(oc_cfg_path.to_str().unwrap())
        );
        assert_eq!(
            child_enabled.get("AGENT_BROWSER_SOCKET_DIR").map(String::as_str),
            Some(socket_dir.to_str().unwrap())
        );
    }

    #[test]
    fn test_media_playback_settings_load_save_and_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("media_settings.json");
        let defaults = MediaPlaybackSettings::default();

        // Missing file -> defaults (link + youtube_music)
        let loaded = load_media_playback_settings(&settings_path, defaults);
        assert_eq!(loaded.mode, MediaPlaybackMode::Link);
        assert_eq!(loaded.browser_music_service, BrowserMusicService::YoutubeMusic);
        assert_eq!(
            loaded.browser_music_service.service_url(),
            Some("https://music.youtube.com")
        );

        // Save and reload
        let updated = MediaPlaybackSettings {
            mode: MediaPlaybackMode::Browser,
            browser_music_service: BrowserMusicService::Auto,
            ..MediaPlaybackSettings::default()
        };
        save_media_playback_settings(&settings_path, &updated).unwrap();
        let reloaded = load_media_playback_settings(&settings_path, defaults);
        assert_eq!(reloaded, updated);
        assert_eq!(reloaded.browser_music_service.service_url(), None);

        // Corrupt file -> safe fallback to defaults
        fs::write(&settings_path, "{not-valid-json").unwrap();
        let fallback = load_media_playback_settings(&settings_path, defaults);
        assert_eq!(fallback, defaults);
    }

    #[test]
    fn test_realtime_input_gain_parsing_clamp_and_non_finite() {
        let default_cfg = AppConfig::load_from_map(&HashMap::new());
        assert!((default_cfg.voice.realtime_input_gain - 3.0).abs() < f32::EPSILON);

        let mut env = HashMap::new();
        env.insert("REALTIME_INPUT_GAIN".to_string(), "4.5".to_string());
        let cfg = AppConfig::load_from_map(&env);
        assert!((cfg.voice.realtime_input_gain - 4.5).abs() < f32::EPSILON);

        env.insert("REALTIME_INPUT_GAIN".to_string(), "15.0".to_string());
        assert!((AppConfig::load_from_map(&env).voice.realtime_input_gain - 8.0).abs() < f32::EPSILON);

        env.insert("REALTIME_INPUT_GAIN".to_string(), "0.1".to_string());
        assert!((AppConfig::load_from_map(&env).voice.realtime_input_gain - 0.5).abs() < f32::EPSILON);

        env.insert("REALTIME_INPUT_GAIN".to_string(), "NaN".to_string());
        assert!((AppConfig::load_from_map(&env).voice.realtime_input_gain - 3.0).abs() < f32::EPSILON);

        env.insert("REALTIME_INPUT_GAIN".to_string(), "inf".to_string());
        assert!((AppConfig::load_from_map(&env).voice.realtime_input_gain - 3.0).abs() < f32::EPSILON);
    }

    #[test]
    fn test_realtime_agc_max_gain_parsing_clamp_and_non_finite() {
        let default_cfg = AppConfig::load_from_map(&HashMap::new());
        assert!((default_cfg.voice.realtime_agc_max_gain - 48.0).abs() < f32::EPSILON);
        assert_eq!(default_cfg.voice.realtime_noise_gate_peak, 55);
        assert!((default_cfg.voice.realtime_idle_timeout_sec - 600.0).abs() < f64::EPSILON);

        let mut env = HashMap::new();
        env.insert("REALTIME_AGC_MAX_GAIN".to_string(), "25.0".to_string());
        env.insert("REALTIME_NOISE_GATE_PEAK".to_string(), "80".to_string());
        let parsed = AppConfig::load_from_map(&env);
        assert!((parsed.voice.realtime_agc_max_gain - 25.0).abs() < f32::EPSILON);
        assert_eq!(parsed.voice.realtime_noise_gate_peak, 80);

        env.insert("REALTIME_AGC_MAX_GAIN".to_string(), "120.0".to_string());
        env.insert("REALTIME_NOISE_GATE_PEAK".to_string(), "9000".to_string());
        let clamped_hi = AppConfig::load_from_map(&env);
        assert!((clamped_hi.voice.realtime_agc_max_gain - 64.0).abs() < f32::EPSILON);
        assert_eq!(clamped_hi.voice.realtime_noise_gate_peak, 4000);

        env.insert("REALTIME_AGC_MAX_GAIN".to_string(), "0.2".to_string());
        env.insert("REALTIME_NOISE_GATE_PEAK".to_string(), "0".to_string());
        let clamped_lo = AppConfig::load_from_map(&env);
        assert!((clamped_lo.voice.realtime_agc_max_gain - 1.0).abs() < f32::EPSILON);
        assert_eq!(clamped_lo.voice.realtime_noise_gate_peak, 55);

        env.insert("REALTIME_AGC_MAX_GAIN".to_string(), "NaN".to_string());
        assert!(
            (AppConfig::load_from_map(&env).voice.realtime_agc_max_gain - 48.0).abs()
                < f32::EPSILON
        );

        env.insert("REALTIME_AGC_MAX_GAIN".to_string(), "inf".to_string());
        assert!(
            (AppConfig::load_from_map(&env).voice.realtime_agc_max_gain - 48.0).abs()
                < f32::EPSILON
        );
    }

    #[test]
    fn test_voice_settings_load_save_legacy_alias_and_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("voice_settings.json");
        let defaults = VoiceSettings {
            pipeline_mode: VoicePipelineMode::Local,
        };

        // Missing file -> defaults
        assert_eq!(load_voice_settings(&settings_path, defaults), defaults);

        // Save and reload
        let updated = VoiceSettings {
            pipeline_mode: VoicePipelineMode::Realtime,
        };
        save_voice_settings(&settings_path, &updated).unwrap();
        assert_eq!(load_voice_settings(&settings_path, defaults), updated);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&settings_path).unwrap())
                .unwrap()["pipeline_mode"],
            "realtime"
        );

        // Legacy persisted "codex_realtime" maps cleanly to VoicePipelineMode::Realtime
        fs::write(&settings_path, r#"{"pipeline_mode":"codex_realtime"}"#).unwrap();
        assert_eq!(
            load_voice_settings(&settings_path, defaults).pipeline_mode,
            VoicePipelineMode::Realtime
        );

        // Corrupt JSON -> safe fallback
        fs::write(&settings_path, "{corrupt").unwrap();
        assert_eq!(load_voice_settings(&settings_path, defaults), defaults);
    }

    #[test]
    fn test_qwen_url_derivation_model_normalization_and_opencode_json_render() {
        assert_eq!(
            derive_qwen_base_url("", "ws-abc123", "ap-southeast-1"),
            "https://ws-abc123.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1"
        );
        assert_eq!(
            derive_qwen_realtime_ws_url("", "ws-abc123", "ap-southeast-1"),
            "wss://ws-abc123.ap-southeast-1.maas.aliyuncs.com/api-ws/v1/realtime"
        );
        assert_eq!(
            derive_qwen_base_url("https://custom.example/v1/", "ws-abc123", "ap-southeast-1"),
            "https://custom.example/v1"
        );
        assert_eq!(
            normalize_opencode_working_model("qwen3.8-omni-flash-realtime"),
            "qwen3.8-omni-flash"
        );

        let dir = tempfile::tempdir().unwrap();
        let opencode_home = dir.path().join("opencode");
        let out_json = opencode_home.join("opencode.json");

        let mut env = HashMap::new();
        env.insert("OPENCODE_WORKSPACE_ID".to_string(), "ws-test1".to_string());
        env.insert("OPENCODE_API_KEY".to_string(), "sk-super-secret-qwen-key".to_string());
        env.insert("T3_BRIDGE_TOKEN".to_string(), "super-secret-t3-tok".to_string());
        env.insert("ENGRAM_ADMIN_TOKEN".to_string(), "super-secret-adm-tok".to_string());
        env.insert(
            "OPENCODE_WORKING_MODEL".to_string(),
            "qwen3.8-omni-flash-realtime".to_string(),
        );
        let cfg = AppConfig::load_from_map(&env);
        assert_eq!(cfg.opencode.working_model, "qwen3.8-omni-flash");
        assert_eq!(cfg.opencode.resolved_front_model(), "qwen3.8-omni-flash");
        assert_eq!(cfg.opencode.front_effort, "none");
        assert_eq!(cfg.opencode.resolved_brain_model(), "qwen3.8-omni-flash");
        assert_eq!(cfg.opencode.brain_effort, "low");
        assert_eq!(cfg.opencode.interactive_effort, "low");
        assert_eq!(cfg.opencode.background_effort, "low");
        assert_eq!(normalize_effort("NONE", "low"), "none");
        assert_eq!(normalize_effort("bogus", "none"), "none");
        assert_eq!(
            cfg.opencode.full_working_model_id(),
            "qwen/qwen3.8-omni-flash"
        );
        assert_eq!(
            cfg.opencode.full_notools_model_id(),
            "qwen/qwen3.8-omni-flash-notools"
        );

        assert!(render_opencode_config_json(&cfg.opencode, &out_json, &env).unwrap());
        let raw = fs::read_to_string(&out_json).unwrap();
        assert!(!raw.contains("sk-super-secret-qwen-key"));
        assert!(!raw.contains("super-secret-t3-tok"));
        assert!(!raw.contains("super-secret-adm-tok"));
        assert!(!raw.contains("thinking_budget"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&out_json).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["default_agent"], "engram_voice");
        assert_eq!(parsed["experimental"]["location_idle_timeout"], false);
        assert_eq!(
            parsed["providers"]["qwen"]["package"],
            "@opencode/ai/providers/openai-compatible"
        );
        assert_eq!(
            parsed["providers"]["qwen"]["settings"]["baseURL"],
            "https://ws-test1.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1"
        );
        assert_eq!(
            parsed["providers"]["qwen"]["settings"]["apiKey"],
            "{env:OPENCODE_PROVIDER_API_KEY}"
        );
        let main_model = &parsed["providers"]["qwen"]["models"]["qwen3.8-omni-flash"];
        assert_eq!(main_model["modelID"], "qwen3.8-omni-flash");
        assert_eq!(main_model["settings"]["reasoningEffort"], "low");
        assert_eq!(main_model["body"]["reasoning_effort"], "low");
        assert_eq!(main_model["body"]["enable_thinking"], true);
        assert_eq!(main_model["body"]["tool_choice"], "auto");
        let variants = main_model["variants"].as_array().expect("variants array");
        assert_eq!(variants.len(), 4);
        assert_eq!(variants[0]["id"], "none");
        assert_eq!(variants[0]["body"]["enable_thinking"], false);
        assert_eq!(variants[1]["id"], "low");
        assert_eq!(variants[1]["body"]["enable_thinking"], true);

        let notools = &parsed["providers"]["qwen"]["models"]["qwen3.8-omni-flash-notools"];
        assert!(notools["body"].get("tool_choice").is_none());
        assert_eq!(notools["modelID"], "qwen3.8-omni-flash");
        assert!(notools.get("id").is_none());
        assert_eq!(notools["settings"]["reasoningEffort"], "none");
        assert_eq!(notools["body"]["reasoning_effort"], "none");
        assert_eq!(notools["body"]["enable_thinking"], false);

        assert_eq!(
            parsed["agents"]["engram_voice"]["model"],
            "qwen/qwen3.8-omni-flash#none"
        );
        assert!(parsed["agents"]["engram_voice"]["system"]
            .as_str()
            .is_some_and(|s| !s.is_empty()));
        assert_eq!(
            parsed["agents"]["engram_voice"]["permissions"][0],
            serde_json::json!({ "action": "*", "resource": "*", "effect": "deny" })
        );
        let voice_perms = parsed["agents"]["engram_voice"]["permissions"]
            .as_array()
            .unwrap();
        assert!(voice_perms.contains(&serde_json::json!({
            "action": "engram-media_station_led_get",
            "resource": "*",
            "effect": "allow"
        })));
        assert!(voice_perms.contains(&serde_json::json!({
            "action": "engram-media_station_led_set",
            "resource": "*",
            "effect": "allow"
        })));
        assert_eq!(
            parsed["agents"]["engram_worker"]["model"],
            "qwen/qwen3.8-omni-flash#low"
        );
        let worker_sys = parsed["agents"]["engram_worker"]["system"]
            .as_str()
            .expect("engram_worker system prompt");
        assert!(!worker_sys.is_empty());
        assert!(worker_sys.contains("media_play_browser_audio"));
        assert!(worker_sys.contains("agent-browser"));
        assert!(worker_sys.contains("noVNC"));
        assert_eq!(parsed["mcp"]["servers"]["engram-media"]["type"], "local");
        assert_eq!(parsed["mcp"]["servers"]["engram-media"]["disabled"], false);
        assert_eq!(parsed["mcp"]["servers"]["engram-media"]["codemode"], false);
        assert_eq!(parsed["mcp"]["servers"]["engram-tasks"]["type"], "local");
        assert_eq!(parsed["mcp"]["servers"]["engram-tasks"]["codemode"], false);
        assert_eq!(parsed["mcp"]["servers"]["engram-memory"]["type"], "local");
        assert_eq!(parsed["mcp"]["servers"]["engram-memory"]["codemode"], false);
        assert_eq!(parsed["websearch"], false);
        assert_eq!(
            parsed["permissions"],
            serde_json::json!([
                { "action": "*", "resource": "*", "effect": "allow" },
                { "action": "websearch", "resource": "*", "effect": "deny" }
            ])
        );
        assert_eq!(
            parsed["agents"]["engram_worker"]["permissions"],
            parsed["permissions"]
        );

        for mode in ["ask", "read-only"] {
            let mut mode_cfg = cfg.opencode.clone();
            mode_cfg.permission_mode = mode.to_string();
            assert!(render_opencode_config_json(&mode_cfg, &out_json, &env).unwrap());
            let mode_parsed: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&out_json).unwrap()).unwrap();
            let rules = mode_parsed["permissions"].as_array().unwrap();
            assert!(rules.contains(&serde_json::json!({
                "action": "websearch",
                "resource": "*",
                "effect": "deny"
            })));
            let expected_webfetch = if mode == "read-only" { "deny" } else { "allow" };
            assert!(rules.contains(&serde_json::json!({
                "action": "webfetch",
                "resource": "*",
                "effect": expected_webfetch
            })));
        }

        // Distinct front_model & brain_model registration + effort split
        let split_env = HashMap::from([
            ("OPENCODE_WORKSPACE_ID".to_string(), "ws-split".to_string()),
            (
                "OPENCODE_WORKING_MODEL".to_string(),
                "qwen3.8-omni-flash".to_string(),
            ),
            ("OPENCODE_INTERACTIVE_EFFORT".to_string(), "low".to_string()),
            ("OPENCODE_BACKGROUND_EFFORT".to_string(), "medium".to_string()),
            (
                "OPENCODE_BRAIN_MODEL".to_string(),
                "qwen3.8-omni-plus".to_string(),
            ),
        ]);
        let split_cfg = AppConfig::load_from_map(&split_env);
        assert_eq!(split_cfg.opencode.resolved_front_model(), "qwen3.8-omni-flash");
        assert_eq!(split_cfg.opencode.resolved_front_effort(), "none");
        assert_eq!(split_cfg.opencode.resolved_brain_model(), "qwen3.8-omni-plus");
        assert_eq!(split_cfg.opencode.resolved_brain_effort(), "medium");
        assert!(render_opencode_config_json(&split_cfg.opencode, &out_json, &split_env).unwrap());
        let split_raw = fs::read_to_string(&out_json).unwrap();
        assert!(!split_raw.contains("thinking_budget"));
        let split_parsed: serde_json::Value = serde_json::from_str(&split_raw).unwrap();
        assert_eq!(
            split_parsed["providers"]["qwen"]["models"]["qwen3.8-omni-plus"]["modelID"],
            "qwen3.8-omni-plus"
        );
        assert_eq!(
            split_parsed["agents"]["engram_voice"]["model"],
            "qwen/qwen3.8-omni-flash#none"
        );
        assert_eq!(
            split_parsed["agents"]["engram_worker"]["model"],
            "qwen/qwen3.8-omni-plus#medium"
        );

        // Non-Qwen models omit DashScope-specific `enable_thinking` while keeping `reasoning_effort`.
        let claude_env = HashMap::from([
            ("OPENCODE_WORKSPACE_ID".to_string(), "ws-claude".to_string()),
            (
                "OPENCODE_WORKING_MODEL".to_string(),
                "claude-haiku-5-5".to_string(),
            ),
        ]);
        let claude_cfg = AppConfig::load_from_map(&claude_env);
        assert!(render_opencode_config_json(&claude_cfg.opencode, &out_json, &claude_env).unwrap());
        let claude_parsed: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&out_json).unwrap()).unwrap();
        let claude_main = &claude_parsed["providers"]["qwen"]["models"]["claude-haiku-5-5"];
        assert_eq!(claude_main["modelID"], "claude-haiku-5-5");
        assert_eq!(claude_main["settings"]["reasoningEffort"], "low");
        assert_eq!(claude_main["body"]["reasoning_effort"], "low");
        assert!(claude_main["body"].get("enable_thinking").is_none());
        let claude_variants = claude_main["variants"].as_array().expect("variants array");
        assert_eq!(claude_variants.len(), 4);
        for v in claude_variants {
            assert!(v["body"].get("enable_thinking").is_none());
            assert_eq!(v["body"]["reasoning_effort"], v["id"]);
        }
        let claude_notools =
            &claude_parsed["providers"]["qwen"]["models"]["claude-haiku-5-5-notools"];
        assert_eq!(claude_notools["modelID"], "claude-haiku-5-5");
        assert_eq!(claude_notools["body"]["reasoning_effort"], "none");
        assert!(claude_notools["body"].get("enable_thinking").is_none());
    }

    #[test]
    fn test_sendspin_format_and_browser_idle_stop_env_parsing() {
        let default_cfg = AppConfig::load_from_map(&HashMap::new());
        assert_eq!(default_cfg.media.sendspin_preferred_format, "opus:48000:16:2");
        assert_eq!(default_cfg.media.browser_audio_idle_stop_sec, 180);

        // Explicit empty SENDSPIN_PREFERRED_FORMAT disables auto-configuration; 0 disables idle-stop
        let mut env = HashMap::new();
        env.insert("SENDSPIN_PREFERRED_FORMAT".to_string(), "".to_string());
        env.insert("BROWSER_AUDIO_IDLE_STOP_SEC".to_string(), "0".to_string());
        let disabled_cfg = AppConfig::load_from_map(&env);
        assert_eq!(disabled_cfg.media.sendspin_preferred_format, "");
        assert_eq!(disabled_cfg.media.browser_audio_idle_stop_sec, 0);

        // Custom values
        env.insert(
            "SENDSPIN_PREFERRED_FORMAT".to_string(),
            "flac:48000:16:2".to_string(),
        );
        env.insert("BROWSER_AUDIO_IDLE_STOP_SEC".to_string(), "300".to_string());
        let custom_cfg = AppConfig::load_from_map(&env);
        assert_eq!(custom_cfg.media.sendspin_preferred_format, "flac:48000:16:2");
        assert_eq!(custom_cfg.media.browser_audio_idle_stop_sec, 300);
    }

    #[test]
    fn test_bark_public_hosts_and_admin_public_url() {
        let mut env = HashMap::new();
        env.insert(
            "BARK_PUBLIC_HOST".to_string(),
            "Bark.Engram.LAN:18099, http://push.home.local/ , bark.engram.lan".to_string(),
        );
        env.insert("ANNOUNCE_PUBLIC_HOST".to_string(), "192.168.1.50".to_string());
        env.insert("ENGRAM_ADMIN_PUBLIC_PORT".to_string(), "80".to_string());

        let cfg = AppConfig::load_from_map(&env);
        assert_eq!(
            cfg.bark.public_hosts,
            vec!["bark.engram.lan".to_string(), "push.home.local".to_string()]
        );
        assert!(cfg.bark.matches_public_host("bark.engram.lan"));
        assert!(cfg.bark.matches_public_host("BARK.ENGRAM.LAN:80"));
        assert!(cfg.bark.matches_public_host("push.home.local.:18099"));
        assert!(!cfg.bark.matches_public_host("engram.lan"));
        assert_eq!(
            cfg.server.admin_ui_public_url().as_deref(),
            Some("http://192.168.1.50/")
        );

        env.insert("ENGRAM_ADMIN_PUBLIC_PORT".to_string(), "18099".to_string());
        let cfg_port = AppConfig::load_from_map(&env);
        assert_eq!(
            cfg_port.server.admin_ui_public_url().as_deref(),
            Some("http://192.168.1.50:18099/")
        );

        env.insert(
            "ENGRAM_ADMIN_PUBLIC_URL".to_string(),
            "http://engram.lan/".to_string(),
        );
        let cfg_explicit = AppConfig::load_from_map(&env);
        assert_eq!(
            cfg_explicit.server.admin_ui_public_url().as_deref(),
            Some("http://engram.lan/")
        );
    }

    #[test]
    fn test_runtime_settings_from_config_clamps_out_of_range_yaml_defaults() {
        let mut dlg_cfg = DialogueConfig::default();
        dlg_cfg.approval_timeout_sec = 999.0;
        dlg_cfg.notify_idle_silence_sec = 0.0;
        dlg_cfg.notify_coalesce_window_sec = 120.0;
        let dlg = DialogueRuntimeSettings::from_dialogue_config(&dlg_cfg);
        assert_eq!(dlg.approval_timeout_sec, MAX_APPROVAL_TIMEOUT_SEC);
        assert_eq!(dlg.notify_idle_silence_sec, MIN_NOTIFY_IDLE_SILENCE_SEC);
        assert_eq!(dlg.notify_coalesce_window_sec, MAX_NOTIFY_COALESCE_WINDOW_SEC);
        assert!(dlg.validate().is_ok());

        let mut oc_cfg = OpenCodeConfig::default();
        oc_cfg.tool_progress_feedback_sec = 0.2;
        let oc_low = OpenCodeRuntimeSettings::from_opencode_config(&oc_cfg);
        assert_eq!(oc_low.tool_progress_feedback_sec, MIN_TOOL_PROGRESS_FEEDBACK_SEC);
        assert!(oc_low.validate().is_ok());

        oc_cfg.tool_progress_feedback_sec = 99.0;
        let oc_high = OpenCodeRuntimeSettings::from_opencode_config(&oc_cfg);
        assert_eq!(oc_high.tool_progress_feedback_sec, MAX_TOOL_PROGRESS_FEEDBACK_SEC);
        assert!(oc_high.validate().is_ok());
    }
}
