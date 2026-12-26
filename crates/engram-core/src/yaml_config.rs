use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::parse_bool;

pub const DEFAULT_YAML_CANDIDATES: &[&str] = &["engram.yaml", "/etc/engram/engram.yaml"];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct YamlConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub station: Option<StationYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<ServerYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notifications: Option<NotificationsYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice: Option<VoiceYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opencode: Option<OpenCodeYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialogue: Option<DialogueYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<MediaYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemoryYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub integrations: Option<IntegrationsYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment: Option<DeploymentYaml>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StationYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub esphome_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub noise_psk: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconnect_min_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconnect_max_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mock_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_correction: Option<RoomCorrectionYaml>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoomCorrectionYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub demo_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tts: Option<ServerTtsYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web: Option<ServerWebYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub announce: Option<ServerAnnounceYaml>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerTtsYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clip_ttl_sec: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerWebYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admin_token: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerAnnounceYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_port: Option<u16>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotificationsYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bark: Option<BarkYaml>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BarkYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_hosts: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_sound: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notify_background_tasks: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_port: Option<u16>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VoiceYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pipeline_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vad: Option<VadYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stt: Option<SttYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tts: Option<TtsYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub realtime: Option<RealtimeYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ml_worker: Option<MlWorkerYaml>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VadYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_speech_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub silence_end_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_speech_timeout_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_utterance_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_sessions: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SttYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantization: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TtsChunkerYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_first_chars: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_first_words: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_next_chars: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clause_split_chars: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_message_max_chars: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TtsSilenceTrimYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lead_pad_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trail_pad_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fade_ms: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TtsYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_threads: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub streaming_single_http: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub normalization: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunker: Option<TtsChunkerYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub silence_trim: Option<TtsSilenceTrimYaml>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RealtimeYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ws_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_detection: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_local: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_gain: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agc_max_gain: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub noise_gate_peak: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_gain: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MlWorkerYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vad_timeout_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mock_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_warmup: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OpenCodeYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills_host_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub working_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub front_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub front_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brain_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brain_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interactive_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_progress_feedback_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_timeout_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mock_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_browser_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playwright_cli_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice_thread: Option<OpenCodeVoiceThreadYaml>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OpenCodeVoiceThreadYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact_turns: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotate_max_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotate_max_turns: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotate_max_age_hours: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotate_idle_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotate_soft_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotate_soft_turns: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_idle_hours: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maintenance_idle_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DialogueYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub follow_up_timeout_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_timeout_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notify_idle_silence_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notify_coalesce_window_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notify_max_queue_size: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings_file: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MediaYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duck_volume: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub radio_fixed_gain_db: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playback_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_music_service: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cast_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub music_assistant: Option<MusicAssistantYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_bridge: Option<BrowserBridgeYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache: Option<MediaCacheYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discovery: Option<MusicDiscoveryYaml>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MusicAssistantYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub player_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sendspin_preferred_format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_level: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BrowserBridgeYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cdp_endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_stop_sec: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_streams: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xvfb_resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_sandbox: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shm_size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cast_encoder: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MediaCacheYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MusicDiscoveryYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub musicbrainz_base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listenbrainz_api_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listenbrainz_labs_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listenbrainz_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lastfm_api_key: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemoryYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub obsidian_vault_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub obsidian_vault_volume: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_embedding_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hf_home: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xdg_cache_home: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub semantic_cache_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub db_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_retention_days: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub obsidian_history_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consolidate_idle_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consolidate_max_turns: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qdrant: Option<QdrantYaml>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QdrantYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mock_mode: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IntegrationsYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub t3: Option<T3Yaml>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct T3Yaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bridge_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bridge_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch_poll_interval_sec: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeploymentYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub services: Option<DeploymentServicesYaml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub autostart: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeploymentServicesYaml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub core: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ml_worker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub t3_bridge: Option<String>,
}

fn put_str(map: &mut HashMap<String, String>, key: &str, value: &Option<String>) {
    if let Some(raw) = value {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            map.insert(key.to_string(), trimmed.to_string());
        }
    }
}

fn put_display<T: ToString>(map: &mut HashMap<String, String>, key: &str, value: &Option<T>) {
    if let Some(v) = value {
        map.insert(key.to_string(), v.to_string());
    }
}

fn put_bool(map: &mut HashMap<String, String>, key: &str, value: &Option<bool>) {
    if let Some(v) = value {
        map.insert(key.to_string(), if *v { "true" } else { "false" }.to_string());
    }
}

fn put_list(map: &mut HashMap<String, String>, key: &str, value: &Option<Vec<String>>) {
    if let Some(items) = value {
        let joined: Vec<&str> = items
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if !joined.is_empty() {
            map.insert(key.to_string(), joined.join(","));
        }
    }
}

impl YamlConfig {
    pub fn parse_str(raw: &str) -> anyhow::Result<Self> {
        if raw.trim().is_empty() {
            return Ok(Self::default());
        }
        if let Ok(serde_yaml::Value::Mapping(map)) = serde_yaml::from_str::<serde_yaml::Value>(raw)
        {
            if map.contains_key(serde_yaml::Value::String("codex".to_string())) {
                anyhow::bail!(
                    "Unmigrated engram.yaml: top-level 'codex:' section is no longer supported. \
                     Run './engram configure' or rename 'codex:' to 'opencode:' and update your \
                     provider/model settings (see engram.example.yaml)."
                );
            }
        }
        let cfg: Self =
            serde_yaml::from_str(raw).map_err(|err| anyhow::anyhow!("Invalid engram.yaml: {err}"))?;
        if let Some(br) = cfg.media.as_ref().and_then(|m| m.browser_bridge.as_ref()) {
            if let Some(ref gpu) = br.gpu {
                let normalized = gpu.trim().to_ascii_lowercase();
                if !matches!(normalized.as_str(), "auto" | "enabled" | "disabled") {
                    anyhow::bail!(
                        "Invalid engram.yaml: media.browser_bridge.gpu={gpu:?} must be one of: auto, enabled, disabled"
                    );
                }
            }
            if let Some(ref enc) = br.cast_encoder {
                let normalized = enc.trim().to_ascii_lowercase();
                if !matches!(normalized.as_str(), "auto" | "vaapi" | "libx264") {
                    anyhow::bail!(
                        "Invalid engram.yaml: media.browser_bridge.cast_encoder={enc:?} must be one of: auto, vaapi, libx264"
                    );
                }
            }
        }
        Ok(cfg)
    }

    pub fn load_file(path: &Path) -> anyhow::Result<Self> {
        let content = fs::read_to_string(path)
            .map_err(|err| anyhow::anyhow!("Failed to read YAML config {}: {err}", path.display()))?;
        Self::parse_str(&content)
            .map_err(|err| anyhow::anyhow!("{} ({})", err, path.display()))
    }

    /// Flatten explicitly set YAML fields into canonical `ENGRAM_*` / service env keys.
    /// Empty string fields are omitted so Compose topology defaults and built-in defaults apply,
    /// except `media.music_assistant.sendspin_preferred_format` where explicit `""` disables auto-config.
    pub fn to_env_map(&self) -> HashMap<String, String> {
        let mut map = HashMap::new();

        if let Some(st) = &self.station {
            put_str(&mut map, "STATION_IP", &st.ip);
            put_str(&mut map, "STATION_MAC", &st.mac);
            put_display(&mut map, "STATION_ESPHOME_PORT", &st.esphome_port);
            put_str(&mut map, "STATION_ESPHOME_NOISE_PSK", &st.noise_psk);
            put_display(&mut map, "STATION_RECONNECT_MIN_SEC", &st.reconnect_min_sec);
            put_display(&mut map, "STATION_RECONNECT_MAX_SEC", &st.reconnect_max_sec);
            put_bool(&mut map, "ENGRAM_STATION_MOCK", &st.mock_mode);
            if let Some(rc) = &st.room_correction {
                put_str(&mut map, "STATION_ROOM_CORRECTION_URL", &rc.url);
                put_display(&mut map, "STATION_ROOM_CORRECTION_TIMEOUT_SECS", &rc.timeout_secs);
            }
        }

        if let Some(srv) = &self.server {
            put_str(&mut map, "ENGRAM_LOG_LEVEL", &srv.log_level);
            put_bool(&mut map, "ENGRAM_DEMO_MODE", &srv.demo_mode);
            if let Some(tts) = &srv.tts {
                put_str(&mut map, "ENGRAM_HOST", &tts.bind_host);
                put_display(&mut map, "ENGRAM_TTS_HTTP_PORT", &tts.port);
                put_display(&mut map, "ENGRAM_PUBLIC_PORT", &tts.public_port);
                put_display(&mut map, "ENGRAM_TTS_CLIP_TTL_SEC", &tts.clip_ttl_sec);
            }
            if let Some(web) = &srv.web {
                put_str(&mut map, "ENGRAM_ADMIN_BIND_HOST", &web.bind_host);
                put_str(&mut map, "ENGRAM_ADMIN_HOST", &web.bind_host);
                put_display(&mut map, "ENGRAM_ADMIN_HTTP_PORT", &web.port);
                put_display(&mut map, "ENGRAM_ADMIN_PUBLIC_PORT", &web.public_port);
                put_str(&mut map, "ENGRAM_ADMIN_PUBLIC_URL", &web.public_url);
                put_str(&mut map, "ENGRAM_ADMIN_TOKEN", &web.admin_token);
            }
            if let Some(ann) = &srv.announce {
                put_str(&mut map, "ANNOUNCE_PUBLIC_BASE_URL", &ann.public_base_url);
                put_str(&mut map, "ANNOUNCE_PUBLIC_HOST", &ann.public_host);
                put_display(&mut map, "ANNOUNCE_PUBLIC_PORT", &ann.public_port);
            }
        }

        if let Some(notif) = &self.notifications {
            if let Some(bark) = &notif.bark {
                put_str(&mut map, "BARK_SERVER_URL", &bark.server_url);
                put_list(&mut map, "BARK_PUBLIC_HOST", &bark.public_hosts);
                put_str(&mut map, "BARK_DEVICE_KEY", &bark.device_key);
                put_str(&mut map, "BARK_DEFAULT_GROUP", &bark.default_group);
                put_str(&mut map, "BARK_DEFAULT_SOUND", &bark.default_sound);
                put_bool(&mut map, "BARK_NOTIFY_BACKGROUND_TASKS", &bark.notify_background_tasks);
                put_display(&mut map, "BARK_TIMEOUT_SEC", &bark.timeout_sec);
                put_display(&mut map, "BARK_HOST_PORT", &bark.host_port);
            }
        }

        if let Some(voice) = &self.voice {
            put_str(&mut map, "VOICE_PIPELINE_MODE", &voice.pipeline_mode);
            put_str(&mut map, "ENGRAM_MODELS_DIR", &voice.models_dir);
            put_str(&mut map, "VOICE_SETTINGS_FILE", &voice.settings_file);
            if let Some(vad) = &voice.vad {
                put_display(&mut map, "VAD_THRESHOLD", &vad.threshold);
                put_display(&mut map, "VAD_MIN_SPEECH_MS", &vad.min_speech_ms);
                put_display(&mut map, "VAD_SILENCE_END_MS", &vad.silence_end_ms);
                put_display(&mut map, "VAD_NO_SPEECH_TIMEOUT_SEC", &vad.no_speech_timeout_sec);
                put_display(&mut map, "VAD_MAX_UTTERANCE_SEC", &vad.max_utterance_sec);
                put_display(&mut map, "VAD_MAX_SESSIONS", &vad.max_sessions);
            }
            if let Some(stt) = &voice.stt {
                put_str(&mut map, "STT_ENGINE", &stt.engine);
                put_str(&mut map, "STT_MODEL", &stt.model);
                put_str(&mut map, "STT_QUANTIZATION", &stt.quantization);
            }
            if let Some(tts) = &voice.tts {
                put_str(&mut map, "TTS_ENGINE", &tts.engine);
                put_str(&mut map, "TTS_VOICE", &tts.voice);
                put_str(&mut map, "TTS_SPEAKER", &tts.speaker);
                put_display(&mut map, "TTS_SAMPLE_RATE", &tts.sample_rate);
                put_display(&mut map, "TTS_SPEED", &tts.speed);
                put_display(&mut map, "TTS_SUPERTONIC_STEPS", &tts.steps);
                put_display(&mut map, "TTS_NUM_THREADS", &tts.num_threads);
                put_bool(&mut map, "TTS_STREAMING_SINGLE_HTTP", &tts.streaming_single_http);
                put_str(&mut map, "TTS_NORMALIZATION", &tts.normalization);
                if let Some(ch) = &tts.chunker {
                    put_display(&mut map, "TTS_CHUNKER_MIN_FIRST_CHARS", &ch.min_first_chars);
                    put_display(&mut map, "TTS_CHUNKER_MIN_FIRST_WORDS", &ch.min_first_words);
                    put_display(&mut map, "TTS_CHUNKER_MIN_NEXT_CHARS", &ch.min_next_chars);
                    put_display(
                        &mut map,
                        "TTS_CHUNKER_CLAUSE_SPLIT_CHARS",
                        &ch.clause_split_chars,
                    );
                    put_display(
                        &mut map,
                        "TTS_CHUNKER_SHORT_MESSAGE_MAX_CHARS",
                        &ch.short_message_max_chars,
                    );
                }
                if let Some(st) = &tts.silence_trim {
                    put_display(&mut map, "TTS_SILENCE_THRESHOLD", &st.threshold);
                    put_display(&mut map, "TTS_SILENCE_LEAD_PAD_MS", &st.lead_pad_ms);
                    put_display(&mut map, "TTS_SILENCE_TRAIL_PAD_MS", &st.trail_pad_ms);
                    put_display(&mut map, "TTS_SILENCE_FADE_MS", &st.fade_ms);
                }
            }
            if let Some(rt) = &voice.realtime {
                put_str(&mut map, "REALTIME_API_KEY", &rt.api_key);
                put_str(&mut map, "REALTIME_MODEL", &rt.model);
                put_str(&mut map, "REALTIME_WS_URL", &rt.ws_url);
                put_str(&mut map, "REALTIME_VOICE", &rt.voice);
                put_str(&mut map, "REALTIME_TURN_DETECTION", &rt.turn_detection);
                put_bool(&mut map, "REALTIME_FALLBACK_LOCAL", &rt.fallback_local);
                put_display(&mut map, "REALTIME_IDLE_TIMEOUT_SEC", &rt.idle_timeout_sec);
                put_display(&mut map, "REALTIME_INPUT_GAIN", &rt.input_gain);
                put_display(&mut map, "REALTIME_AGC_MAX_GAIN", &rt.agc_max_gain);
                put_display(&mut map, "REALTIME_NOISE_GATE_PEAK", &rt.noise_gate_peak);
                put_display(&mut map, "REALTIME_OUTPUT_GAIN", &rt.output_gain);
                put_str(&mut map, "REALTIME_PROMPT", &rt.prompt);
            }
            if let Some(ml) = &voice.ml_worker {
                put_str(&mut map, "ML_WORKER_URL", &ml.url);
                put_display(&mut map, "ML_WORKER_TIMEOUT_SEC", &ml.timeout_sec);
                put_display(&mut map, "ML_WORKER_VAD_TIMEOUT_SEC", &ml.vad_timeout_sec);
                put_bool(&mut map, "ENGRAM_ML_MOCK", &ml.mock_mode);
                put_bool(&mut map, "ML_WORKER_SKIP_WARMUP", &ml.skip_warmup);
            }
        }

        if let Some(oc) = &self.opencode {
            put_str(&mut map, "OPENCODE_TRANSPORT", &oc.transport);
            put_str(&mut map, "OPENCODE_BIN", &oc.bin);
            put_display(&mut map, "OPENCODE_PORT", &oc.port);
            put_str(&mut map, "OPENCODE_SERVER_URL", &oc.server_url);
            put_str(&mut map, "OPENCODE_SERVER_PASSWORD", &oc.server_password);
            put_str(&mut map, "OPENCODE_WORKDIR", &oc.workdir);
            put_str(&mut map, "OPENCODE_HOME", &oc.home);
            put_str(&mut map, "ENGRAM_SKILLS_DIR", &oc.skills_dir);
            put_str(&mut map, "OPENCODE_PROVIDER", &oc.provider);
            put_str(&mut map, "OPENCODE_API_KEY", &oc.api_key);
            put_str(&mut map, "OPENCODE_REGION", &oc.region);
            put_str(&mut map, "OPENCODE_WORKSPACE_ID", &oc.workspace_id);
            put_str(&mut map, "OPENCODE_BASE_URL", &oc.base_url);
            put_str(&mut map, "OPENCODE_WORKING_MODEL", &oc.working_model);
            put_str(&mut map, "OPENCODE_FRONT_MODEL", &oc.front_model);
            put_str(&mut map, "OPENCODE_FRONT_EFFORT", &oc.front_effort);
            put_str(&mut map, "OPENCODE_BRAIN_MODEL", &oc.brain_model);
            put_str(&mut map, "OPENCODE_BRAIN_EFFORT", &oc.brain_effort);
            put_str(&mut map, "OPENCODE_INTERACTIVE_EFFORT", &oc.interactive_effort);
            put_str(&mut map, "OPENCODE_BACKGROUND_EFFORT", &oc.background_effort);
            put_str(&mut map, "OPENCODE_TOOL_CHOICE", &oc.tool_choice);
            put_str(&mut map, "OPENCODE_REASONING_SUMMARY", &oc.reasoning_summary);
            put_str(&mut map, "OPENCODE_PERMISSION_MODE", &oc.permission_mode);
            put_display(
                &mut map,
                "OPENCODE_TOOL_PROGRESS_SEC",
                &oc.tool_progress_feedback_sec,
            );
            put_display(
                &mut map,
                "OPENCODE_APPROVAL_TIMEOUT_SEC",
                &oc.approval_timeout_sec,
            );
            put_bool(&mut map, "ENGRAM_OPENCODE_MOCK", &oc.mock_mode);
            let agent_browser_enabled = oc.agent_browser_enabled.or(oc.playwright_cli_enabled);
            put_bool(&mut map, "AGENT_BROWSER_ENABLED", &agent_browser_enabled);
            if let Some(vt) = &oc.voice_thread {
                put_display(
                    &mut map,
                    "OPENCODE_VOICE_THREAD_COMPACT_TOKENS",
                    &vt.compact_tokens,
                );
                put_display(
                    &mut map,
                    "OPENCODE_VOICE_THREAD_COMPACT_TURNS",
                    &vt.compact_turns,
                );
                put_display(
                    &mut map,
                    "OPENCODE_VOICE_THREAD_ROTATE_MAX_TOKENS",
                    &vt.rotate_max_tokens,
                );
                put_display(
                    &mut map,
                    "OPENCODE_VOICE_THREAD_ROTATE_MAX_TURNS",
                    &vt.rotate_max_turns,
                );
                put_display(
                    &mut map,
                    "OPENCODE_VOICE_THREAD_ROTATE_MAX_AGE_HOURS",
                    &vt.rotate_max_age_hours,
                );
                put_display(
                    &mut map,
                    "OPENCODE_VOICE_THREAD_ROTATE_IDLE_SEC",
                    &vt.rotate_idle_sec,
                );
                put_display(
                    &mut map,
                    "OPENCODE_VOICE_THREAD_ROTATE_SOFT_TOKENS",
                    &vt.rotate_soft_tokens,
                );
                put_display(
                    &mut map,
                    "OPENCODE_VOICE_THREAD_ROTATE_SOFT_TURNS",
                    &vt.rotate_soft_turns,
                );
                put_display(
                    &mut map,
                    "OPENCODE_VOICE_THREAD_STALE_IDLE_HOURS",
                    &vt.stale_idle_hours,
                );
                put_display(
                    &mut map,
                    "OPENCODE_VOICE_THREAD_MAINTENANCE_IDLE_SEC",
                    &vt.maintenance_idle_sec,
                );
                put_str(&mut map, "OPENCODE_VOICE_THREAD_FILE", &vt.file);
            }
        }

        if let Some(dlg) = &self.dialogue {
            put_display(&mut map, "FOLLOW_UP_TIMEOUT_SEC", &dlg.follow_up_timeout_sec);
            put_display(&mut map, "APPROVAL_TIMEOUT_SEC", &dlg.approval_timeout_sec);
            put_display(&mut map, "NOTIFY_IDLE_SILENCE_SEC", &dlg.notify_idle_silence_sec);
            put_display(
                &mut map,
                "NOTIFY_COALESCE_WINDOW_SEC",
                &dlg.notify_coalesce_window_sec,
            );
            put_display(&mut map, "NOTIFY_MAX_QUEUE_SIZE", &dlg.notify_max_queue_size);
            put_str(&mut map, "DIALOGUE_SETTINGS_FILE", &dlg.settings_file);
        }

        if let Some(media) = &self.media {
            put_display(&mut map, "MEDIA_DUCK_VOLUME", &media.duck_volume);
            put_display(&mut map, "MEDIA_RADIO_FIXED_GAIN_DB", &media.radio_fixed_gain_db);
            put_str(&mut map, "MEDIA_PLAYBACK_MODE", &media.playback_mode);
            put_str(&mut map, "BROWSER_MUSIC_SERVICE", &media.browser_music_service);
            put_str(&mut map, "MEDIA_SETTINGS_FILE", &media.settings_file);
            put_str(&mut map, "BROWSER_CAST_FILE", &media.cast_file);
            if let Some(ma) = &media.music_assistant {
                put_str(&mut map, "MUSIC_ASSISTANT_URL", &ma.url);
                put_str(&mut map, "MUSIC_ASSISTANT_TOKEN", &ma.token);
                put_str(&mut map, "MUSIC_ASSISTANT_AUTH_FILE", &ma.auth_file);
                put_str(&mut map, "MUSIC_ASSISTANT_PLAYER_NAME", &ma.player_name);
                if let Some(fmt) = &ma.sendspin_preferred_format {
                    map.insert("SENDSPIN_PREFERRED_FORMAT".to_string(), fmt.trim().to_string());
                }
                put_display(&mut map, "MUSIC_ASSISTANT_HOST_PORT", &ma.host_port);
                put_str(&mut map, "MUSIC_ASSISTANT_LOG_LEVEL", &ma.log_level);
            }
            if let Some(br) = &media.browser_bridge {
                put_str(&mut map, "BROWSER_AUDIO_BRIDGE_URL", &br.url);
                put_str(&mut map, "BROWSER_AUDIO_STREAM_URL", &br.stream_url);
                put_str(&mut map, "BROWSER_CDP_ENDPOINT", &br.cdp_endpoint);
                put_display(&mut map, "BROWSER_BRIDGE_HOST_PORT", &br.host_port);
                put_display(&mut map, "BROWSER_AUDIO_IDLE_STOP_SEC", &br.idle_stop_sec);
                put_display(&mut map, "BRIDGE_MAX_STREAMS", &br.max_streams);
                put_str(&mut map, "XVFB_RESOLUTION", &br.xvfb_resolution);
                put_str(&mut map, "BROWSER_WINDOW_SIZE", &br.window_size);
                put_bool(&mut map, "BROWSER_NO_SANDBOX", &br.no_sandbox);
                put_str(&mut map, "BROWSER_GPU", &br.gpu);
                put_str(&mut map, "BROWSER_SHM_SIZE", &br.shm_size);
                put_str(&mut map, "BROWSER_CAST_ENCODER", &br.cast_encoder);
            }
            if let Some(cache) = &media.cache {
                put_str(&mut map, "MEDIA_CACHE_DIR", &cache.dir);
                put_display(&mut map, "MEDIA_CACHE_MAX_BYTES", &cache.max_bytes);
                put_str(&mut map, "MEDIA_CACHE_BASE_URL", &cache.base_url);
            }
            if let Some(disc) = &media.discovery {
                put_str(&mut map, "MUSICBRAINZ_BASE_URL", &disc.musicbrainz_base_url);
                put_str(&mut map, "LISTENBRAINZ_API_URL", &disc.listenbrainz_api_url);
                put_str(&mut map, "LISTENBRAINZ_LABS_URL", &disc.listenbrainz_labs_url);
                put_str(&mut map, "MUSIC_KNOWLEDGE_CACHE_DIR", &disc.cache_dir);
                put_str(&mut map, "MUSIC_KNOWLEDGE_USER_AGENT", &disc.user_agent);
                put_str(&mut map, "LISTENBRAINZ_TOKEN", &disc.listenbrainz_token);
                put_str(&mut map, "LASTFM_API_KEY", &disc.lastfm_api_key);
            }
        }

        if let Some(mem) = &self.memory {
            put_str(&mut map, "OBSIDIAN_VAULT_PATH", &mem.obsidian_vault_path);
            put_str(&mut map, "OBSIDIAN_VAULT_VOLUME", &mem.obsidian_vault_volume);
            put_str(&mut map, "LOCAL_EMBEDDING_MODEL", &mem.local_embedding_model);
            put_str(&mut map, "HF_HOME", &mem.hf_home);
            put_str(&mut map, "XDG_CACHE_HOME", &mem.xdg_cache_home);
            put_str(&mut map, "MEMORY_SEMANTIC_CACHE_FILE", &mem.semantic_cache_file);
            put_str(&mut map, "ENGRAM_DB_PATH", &mem.db_path);
            put_display(
                &mut map,
                "MEMORY_HISTORY_RETENTION_DAYS",
                &mem.history_retention_days,
            );
            put_bool(
                &mut map,
                "MEMORY_OBSIDIAN_HISTORY_ENABLED",
                &mem.obsidian_history_enabled,
            );
            put_display(&mut map, "MEMORY_CONSOLIDATE_IDLE_SEC", &mem.consolidate_idle_sec);
            put_display(&mut map, "MEMORY_CONSOLIDATE_MAX_TURNS", &mem.consolidate_max_turns);
            if let Some(q) = &mem.qdrant {
                put_str(&mut map, "QDRANT_URL", &q.url);
                put_str(&mut map, "QDRANT_COLLECTION", &q.collection);
                put_str(&mut map, "QDRANT_API_KEY", &q.api_key);
                put_bool(&mut map, "QDRANT_MOCK", &q.mock_mode);
            }
        }

        if let Some(int) = &self.integrations {
            if let Some(t3) = &int.t3 {
                put_str(&mut map, "T3_BRIDGE_URL", &t3.bridge_url);
                put_str(&mut map, "T3_BRIDGE_TOKEN", &t3.bridge_token);
                put_display(&mut map, "T3_BRIDGE_CONNECT_TIMEOUT_MS", &t3.connect_timeout_ms);
                put_display(&mut map, "T3_BRIDGE_REQUEST_TIMEOUT_MS", &t3.request_timeout_ms);
                put_display(&mut map, "T3_WATCH_POLL_INTERVAL_SEC", &t3.watch_poll_interval_sec);
            }
        }

        map
    }
}

pub fn resolve_yaml_config_path(os_env: &HashMap<String, String>) -> Option<PathBuf> {
    if let Some(explicit) = os_env
        .get("ENGRAM_CONFIG")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
        return None;
    }
    DEFAULT_YAML_CANDIDATES
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

/// Merge configuration sources in deterministic precedence order:
///   1. Compose/CLI topology defaults (`ENGRAM_DEFAULT_<KEY>`)
///   2. `engram.yaml` (strict typed YAML schema)
///   3. Explicit OS environment variables (non-empty values win; `SENDSPIN_PREFERRED_FORMAT` allows empty)
pub fn build_merged_env_map(
    os_env: &HashMap<String, String>,
) -> anyhow::Result<(HashMap<String, String>, Option<PathBuf>)> {
    let mut merged = HashMap::new();

    // 1. Compose/CLI topology defaults: ENGRAM_DEFAULT_<KEY>=<VALUE>
    for (k, v) in os_env {
        if let Some(target_key) = k.strip_prefix("ENGRAM_DEFAULT_") {
            let trimmed = v.trim();
            if !target_key.is_empty() && !trimmed.is_empty() {
                merged.insert(target_key.to_string(), trimmed.to_string());
            }
        }
    }

    // 2. Structured engram.yaml (primary config)
    let loaded_yaml_path = resolve_yaml_config_path(os_env);
    if let Some(ref yaml_path) = loaded_yaml_path {
        let yaml_cfg = YamlConfig::load_file(yaml_path)?;
        for (k, v) in yaml_cfg.to_env_map() {
            merged.insert(k, v);
        }
    }

    // 3. Explicit OS environment overrides (skip ENGRAM_DEFAULT_* and empty placeholders).
    // Clear lower-precedence YAML/default aliases whenever OS env sets any key in the group.
    const ALIAS_GROUPS: &[&[&str]] = &[
        &["OPENCODE_API_KEY", "OPENCODE_PROVIDER_API_KEY", "DASHSCOPE_API_KEY"],
        &["OPENCODE_SERVER_PASSWORD", "OPENCODE_PASSWORD"],
        &["AGENT_BROWSER_ENABLED", "PLAYWRIGHT_CLI_ENABLED"],
    ];
    for group in ALIAS_GROUPS {
        let os_overrides_group = group
            .iter()
            .any(|key| os_env.get(*key).is_some_and(|v| !v.trim().is_empty()));
        if os_overrides_group {
            for key in *group {
                merged.remove(*key);
            }
        }
    }
    for (k, v) in os_env {
        if k.starts_with("ENGRAM_DEFAULT_") {
            continue;
        }
        if !v.trim().is_empty() || k == "SENDSPIN_PREFERRED_FORMAT" {
            merged.insert(k.clone(), v.clone());
        }
    }

    // In Linux host-networking mode (`ENGRAM_LINUX_HOST_NET=1`), bind directly to public ports
    // unless explicit internal ports were overridden in OS env.
    let linux_host_net = os_env
        .get("ENGRAM_LINUX_HOST_NET")
        .map(|v| parse_bool(v))
        .unwrap_or(false);
    if linux_host_net {
        let has_explicit_os = |key: &str| {
            os_env
                .get(key)
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false)
        };
        if !has_explicit_os("ENGRAM_TTS_HTTP_PORT") {
            if let Some(pub_port) = merged.get("ENGRAM_PUBLIC_PORT").cloned() {
                merged.insert("ENGRAM_TTS_HTTP_PORT".to_string(), pub_port);
            }
        }
        if !has_explicit_os("ENGRAM_ADMIN_HTTP_PORT") {
            if let Some(admin_pub) = merged.get("ENGRAM_ADMIN_PUBLIC_PORT").cloned() {
                merged.insert("ENGRAM_ADMIN_HTTP_PORT".to_string(), admin_pub.clone());
                if !has_explicit_os("ENGRAM_CORE_INTERNAL_URL") {
                    merged.insert(
                        "ENGRAM_CORE_INTERNAL_URL".to_string(),
                        format!("http://127.0.0.1:{admin_pub}"),
                    );
                }
            }
        }
    }

    Ok((merged, loaded_yaml_path))
}

/// Keys forwarded to child processes spawned by `engram-core` (`opencode serve`, MCP servers,
/// `engram-t3`) so secrets and settings defined only in `engram.yaml` are available.
pub const OPENCODE_CHILD_ENV_KEYS: &[&str] = &[
    "ENGRAM_CORE_INTERNAL_URL",
    "ENGRAM_ADMIN_TOKEN",
    "MUSIC_ASSISTANT_URL",
    "MUSIC_ASSISTANT_TOKEN",
    "MUSIC_ASSISTANT_AUTH_FILE",
    "MUSIC_ASSISTANT_PLAYER_NAME",
    "MEDIA_DUCK_VOLUME",
    "BROWSER_AUDIO_BRIDGE_URL",
    "BROWSER_AUDIO_STREAM_URL",
    "AGENT_BROWSER_CDP",
    "AGENT_BROWSER_CONFIG",
    "AGENT_BROWSER_SOCKET_DIR",
    "AGENT_BROWSER_NO_XVFB",
    "AGENT_BROWSER_NO_VERSION_CHECK",
    "AGENT_BROWSER_ENABLED",
    "MEDIA_CACHE_DIR",
    "MEDIA_CACHE_MAX_BYTES",
    "MEDIA_CACHE_BASE_URL",
    "MUSICBRAINZ_BASE_URL",
    "LISTENBRAINZ_API_URL",
    "LISTENBRAINZ_LABS_URL",
    "MUSIC_KNOWLEDGE_CACHE_DIR",
    "MUSIC_KNOWLEDGE_USER_AGENT",
    "LISTENBRAINZ_TOKEN",
    "LASTFM_API_KEY",
    "OBSIDIAN_VAULT_PATH",
    "QDRANT_URL",
    "QDRANT_COLLECTION",
    "QDRANT_API_KEY",
    "T3_BRIDGE_URL",
    "T3_BRIDGE_TOKEN",
    "T3_BRIDGE_CONNECT_TIMEOUT_MS",
    "T3_BRIDGE_REQUEST_TIMEOUT_MS",
];

pub fn collect_opencode_child_env(merged: &HashMap<String, String>) -> HashMap<String, String> {
    let mut child = HashMap::new();
    for key in OPENCODE_CHILD_ENV_KEYS {
        if let Some(val) = merged.get(*key) {
            if !val.trim().is_empty() {
                child.insert((*key).to_string(), val.clone());
            }
        }
    }
    child
}

#[derive(Debug, Clone, Default)]
pub struct YamlCredentialsPatch {
    pub opencode_api_key: Option<String>,
    pub alibaba_api_key: Option<String>,
    pub workspace_id: Option<String>,
}

fn line_indent(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b' ').count()
}

fn is_blank_or_comment(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty() || trimmed.starts_with('#')
}

fn matches_yaml_key(trimmed: &str, key: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix(key) else {
        return false;
    };
    let Some(after_colon) = rest.strip_prefix(':') else {
        return false;
    };
    after_colon.is_empty()
        || after_colon.starts_with(' ')
        || after_colon.starts_with('\t')
        || after_colon.starts_with('#')
}

fn section_end(lines: &[String], header_idx: usize, header_indent: usize, limit: usize) -> usize {
    for (idx, line) in lines.iter().enumerate().take(limit).skip(header_idx + 1) {
        if !is_blank_or_comment(line) && line_indent(line) <= header_indent {
            return idx;
        }
    }
    limit
}

fn last_content_line_in_range(lines: &[String], start: usize, end: usize) -> Option<usize> {
    (start..end).rev().find(|&i| !is_blank_or_comment(&lines[i]))
}

#[derive(Debug, Clone, Default)]
pub struct YamlVoiceLocalPatch {
    pub vad_threshold: Option<f64>,
    pub vad_min_speech_ms: Option<u32>,
    pub vad_silence_end_ms: Option<u32>,
    pub vad_no_speech_timeout_sec: Option<f64>,
    pub vad_max_utterance_sec: Option<f64>,
    pub stt_engine: Option<String>,
    pub stt_model: Option<String>,
    pub stt_quantization: Option<String>,
    pub tts_engine: Option<String>,
    pub tts_voice: Option<String>,
    pub tts_speaker: Option<String>,
    pub tts_speed: Option<f64>,
    pub tts_steps: Option<u32>,
    pub tts_sample_rate: Option<u32>,
    pub tts_normalization: Option<String>,
    pub tts_chunker_min_first_chars: Option<usize>,
    pub tts_chunker_min_first_words: Option<usize>,
    pub tts_chunker_min_next_chars: Option<usize>,
    pub tts_chunker_clause_split_chars: Option<usize>,
    pub tts_chunker_short_message_max_chars: Option<usize>,
    pub tts_silence_threshold: Option<f64>,
    pub tts_silence_lead_pad_ms: Option<u32>,
    pub tts_silence_trail_pad_ms: Option<u32>,
    pub tts_silence_fade_ms: Option<u32>,
}

fn format_yaml_f64(v: f64) -> String {
    let rounded = (v * 10_000.0).round() / 10_000.0;
    if rounded.fract() == 0.0 {
        format!("{rounded:.1}")
    } else {
        format!("{rounded:.4}").trim_end_matches('0').to_string()
    }
}

// shortcut: line-based YAML section updater assumes standard 2-space block mappings; upgrade to a CST YAML editor if flow-style sections need in-place editing
fn upsert_yaml_raw(lines: &mut Vec<String>, path: &[&str], rendered: &str) {
    let mut range_start = 0usize;
    let mut range_end = lines.len();
    let mut parent_indent: Option<usize> = None;

    for (depth, &seg) in path.iter().enumerate() {
        let is_leaf = depth + 1 == path.len();
        let child_indent = match parent_indent {
            None => 0usize,
            Some(p_ind) => (range_start..range_end)
                .find(|&i| !is_blank_or_comment(&lines[i]) && line_indent(&lines[i]) > p_ind)
                .map(|i| line_indent(&lines[i]))
                .unwrap_or(p_ind + 2),
        };

        let found = (range_start..range_end).find(|&i| {
            !is_blank_or_comment(&lines[i])
                && line_indent(&lines[i]) == child_indent
                && matches_yaml_key(lines[i][child_indent..].trim_end(), seg)
        });

        if let Some(idx) = found {
            if is_leaf {
                lines[idx] = format!("{}{}: {}", " ".repeat(child_indent), seg, rendered);
                return;
            }
            // Normalize inline empty map/null header (e.g. `realtime: {}`) so children can be nested.
            let after_colon = lines[idx][child_indent + seg.len() + 1..].trim();
            let before_comment = after_colon.split('#').next().unwrap_or("").trim();
            if matches!(before_comment, "{}" | "null" | "~") {
                lines[idx] = format!("{}{}:", " ".repeat(child_indent), seg);
            }
            range_end = section_end(lines, idx, child_indent, range_end);
            range_start = idx + 1;
            parent_indent = Some(child_indent);
        } else {
            let insert_at = last_content_line_in_range(lines, range_start, range_end)
                .map(|i| i + 1)
                .unwrap_or(range_start);
            let mut new_lines = Vec::new();
            if depth == 0 && insert_at > 0 && !lines[insert_at - 1].trim().is_empty() {
                new_lines.push(String::new());
            }
            let mut ind = child_indent;
            for (offset, &rem) in path[depth..].iter().enumerate() {
                if offset + 1 == path[depth..].len() {
                    new_lines.push(format!("{}{}: {}", " ".repeat(ind), rem, rendered));
                } else {
                    new_lines.push(format!("{}{}:", " ".repeat(ind), rem));
                    ind += 2;
                }
            }
            lines.splice(insert_at..insert_at, new_lines);
            return;
        }
    }
}

fn upsert_yaml_scalar(lines: &mut Vec<String>, path: &[&str], value: &str) {
    let quoted = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string());
    upsert_yaml_raw(lines, path, &quoted);
}

fn update_yaml_lines(path: &Path, mutate: impl FnOnce(&mut Vec<String>)) -> anyhow::Result<()> {
    let existing = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => {
            return Err(anyhow::anyhow!(
                "Failed to read YAML config {}: {err}",
                path.display()
            ));
        }
    };

    let mut lines: Vec<String> = existing.lines().map(ToString::to_string).collect();
    mutate(&mut lines);

    let mut updated = lines.join("\n");
    if !updated.ends_with('\n') {
        updated.push('\n');
    }

    // Validate before touching disk so we never persist malformed YAML.
    YamlConfig::parse_str(&updated)
        .map_err(|err| anyhow::anyhow!("Updated YAML failed schema validation: {err}"))?;

    #[cfg(unix)]
    let mode = fs::metadata(path)
        .map(|m| {
            use std::os::unix::fs::PermissionsExt;
            let cur = m.permissions().mode() & 0o777;
            if cur & 0o077 == 0 { cur } else { 0o600 }
        })
        .unwrap_or(0o600);
    #[cfg(not(unix))]
    let mode = 0o600u32;

    if let Err(err) = crate::config::atomic_write_file_mode(path, updated.as_bytes(), Some(mode)) {
        // Fallback for Docker single-file bind mounts where rename onto mountpoint returns EBUSY/EXDEV.
        let is_mount_rename_err = err
            .downcast_ref::<std::io::Error>()
            .and_then(|io| io.raw_os_error())
            .is_some_and(|code| code == libc::EBUSY || code == libc::EXDEV);
        if !is_mount_rename_err {
            return Err(err);
        }
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(path)?;
        f.write_all(updated.as_bytes())?;
        f.sync_all()?;
    }
    Ok(())
}

/// Atomically update `opencode.api_key`, `voice.realtime.api_key`, and/or `opencode.workspace_id`
/// in `engram.yaml` while preserving comments and unrelated configuration.
pub fn update_yaml_credentials(path: &Path, patch: &YamlCredentialsPatch) -> anyhow::Result<()> {
    update_yaml_lines(path, |lines| {
        if let Some(ref key) = patch.opencode_api_key {
            upsert_yaml_scalar(lines, &["opencode", "api_key"], key);
        }
        if let Some(ref ws) = patch.workspace_id {
            upsert_yaml_scalar(lines, &["opencode", "workspace_id"], ws);
        }
        if let Some(ref key) = patch.alibaba_api_key {
            upsert_yaml_scalar(lines, &["voice", "realtime", "api_key"], key);
        }
    })
}

/// Atomically update `voice.realtime.output_gain` in `engram.yaml` while preserving comments
/// and unrelated configuration.
pub fn update_yaml_realtime_output_gain(path: &Path, output_gain: f64) -> anyhow::Result<()> {
    update_yaml_lines(path, |lines| {
        upsert_yaml_raw(
            lines,
            &["voice", "realtime", "output_gain"],
            &format_yaml_f64(output_gain),
        );
    })
}

/// Atomically update `voice.vad.*`, `voice.stt.*`, and/or `voice.tts.*` fields in `engram.yaml`
/// while preserving comments and unrelated configuration.
pub fn update_yaml_voice_local_settings(
    path: &Path,
    patch: &YamlVoiceLocalPatch,
) -> anyhow::Result<()> {
    update_yaml_lines(path, |lines| {
        if let Some(v) = patch.vad_threshold {
            upsert_yaml_raw(lines, &["voice", "vad", "threshold"], &format_yaml_f64(v));
        }
        if let Some(v) = patch.vad_min_speech_ms {
            upsert_yaml_raw(lines, &["voice", "vad", "min_speech_ms"], &v.to_string());
        }
        if let Some(v) = patch.vad_silence_end_ms {
            upsert_yaml_raw(lines, &["voice", "vad", "silence_end_ms"], &v.to_string());
        }
        if let Some(v) = patch.vad_no_speech_timeout_sec {
            upsert_yaml_raw(
                lines,
                &["voice", "vad", "no_speech_timeout_sec"],
                &format_yaml_f64(v),
            );
        }
        if let Some(v) = patch.vad_max_utterance_sec {
            upsert_yaml_raw(
                lines,
                &["voice", "vad", "max_utterance_sec"],
                &format_yaml_f64(v),
            );
        }
        if let Some(ref v) = patch.stt_engine {
            upsert_yaml_scalar(lines, &["voice", "stt", "engine"], v);
        }
        if let Some(ref v) = patch.stt_model {
            upsert_yaml_scalar(lines, &["voice", "stt", "model"], v);
        }
        if let Some(ref v) = patch.stt_quantization {
            upsert_yaml_scalar(lines, &["voice", "stt", "quantization"], v);
        }
        if let Some(ref v) = patch.tts_engine {
            upsert_yaml_scalar(lines, &["voice", "tts", "engine"], v);
        }
        if let Some(ref v) = patch.tts_voice {
            upsert_yaml_scalar(lines, &["voice", "tts", "voice"], v);
        }
        if let Some(ref v) = patch.tts_speaker {
            upsert_yaml_scalar(lines, &["voice", "tts", "speaker"], v);
        }
        if let Some(v) = patch.tts_speed {
            upsert_yaml_raw(lines, &["voice", "tts", "speed"], &format_yaml_f64(v));
        }
        if let Some(v) = patch.tts_steps {
            upsert_yaml_raw(lines, &["voice", "tts", "steps"], &v.to_string());
        }
        if let Some(v) = patch.tts_sample_rate {
            upsert_yaml_raw(lines, &["voice", "tts", "sample_rate"], &v.to_string());
        }
        if let Some(ref v) = patch.tts_normalization {
            upsert_yaml_scalar(lines, &["voice", "tts", "normalization"], v);
        }
        if let Some(v) = patch.tts_chunker_min_first_chars {
            upsert_yaml_raw(
                lines,
                &["voice", "tts", "chunker", "min_first_chars"],
                &v.to_string(),
            );
        }
        if let Some(v) = patch.tts_chunker_min_first_words {
            upsert_yaml_raw(
                lines,
                &["voice", "tts", "chunker", "min_first_words"],
                &v.to_string(),
            );
        }
        if let Some(v) = patch.tts_chunker_min_next_chars {
            upsert_yaml_raw(
                lines,
                &["voice", "tts", "chunker", "min_next_chars"],
                &v.to_string(),
            );
        }
        if let Some(v) = patch.tts_chunker_clause_split_chars {
            upsert_yaml_raw(
                lines,
                &["voice", "tts", "chunker", "clause_split_chars"],
                &v.to_string(),
            );
        }
        if let Some(v) = patch.tts_chunker_short_message_max_chars {
            upsert_yaml_raw(
                lines,
                &["voice", "tts", "chunker", "short_message_max_chars"],
                &v.to_string(),
            );
        }
        if let Some(v) = patch.tts_silence_threshold {
            upsert_yaml_raw(
                lines,
                &["voice", "tts", "silence_trim", "threshold"],
                &format_yaml_f64(v),
            );
        }
        if let Some(v) = patch.tts_silence_lead_pad_ms {
            upsert_yaml_raw(
                lines,
                &["voice", "tts", "silence_trim", "lead_pad_ms"],
                &v.to_string(),
            );
        }
        if let Some(v) = patch.tts_silence_trail_pad_ms {
            upsert_yaml_raw(
                lines,
                &["voice", "tts", "silence_trim", "trail_pad_ms"],
                &v.to_string(),
            );
        }
        if let Some(v) = patch.tts_silence_fade_ms {
            upsert_yaml_raw(
                lines,
                &["voice", "tts", "silence_trim", "fade_ms"],
                &v.to_string(),
            );
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;

    #[test]
    fn example_yaml_parses_under_strict_schema() {
        let example_path = Path::new("../../engram.example.yaml");
        let cfg = YamlConfig::load_file(example_path).expect("engram.example.yaml must parse");
        let env_map = cfg.to_env_map();
        assert_eq!(env_map.get("ENGRAM_ADMIN_PUBLIC_PORT").map(String::as_str), Some("18099"));
        assert_eq!(env_map.get("STT_ENGINE").map(String::as_str), Some("gigaam_onnx"));
        assert_eq!(env_map.get("TTS_ENGINE").map(String::as_str), Some("supertonic"));
        assert_eq!(env_map.get("TTS_VOICE").map(String::as_str), Some("F1"));
        assert_eq!(env_map.get("TTS_SPEED").map(String::as_str), Some("1.05"));
        assert_eq!(env_map.get("TTS_SUPERTONIC_STEPS").map(String::as_str), Some("5"));
        assert_eq!(env_map.get("TTS_NORMALIZATION").map(String::as_str), Some("tts"));
        assert_eq!(env_map.get("VAD_SILENCE_END_MS").map(String::as_str), Some("900"));
        assert_eq!(env_map.get("TTS_CHUNKER_MIN_FIRST_CHARS").map(String::as_str), Some("18"));
        assert_eq!(env_map.get("TTS_CHUNKER_MIN_FIRST_WORDS").map(String::as_str), Some("3"));
        assert_eq!(env_map.get("TTS_CHUNKER_MIN_NEXT_CHARS").map(String::as_str), Some("12"));
        assert_eq!(env_map.get("TTS_CHUNKER_CLAUSE_SPLIT_CHARS").map(String::as_str), Some("80"));
        assert_eq!(
            env_map.get("TTS_CHUNKER_SHORT_MESSAGE_MAX_CHARS").map(String::as_str),
            Some("60")
        );
        assert_eq!(env_map.get("VOICE_PIPELINE_MODE").map(String::as_str), Some("realtime"));
        assert_eq!(env_map.get("REALTIME_VOICE").map(String::as_str), Some("Tina"));
        assert_eq!(
            env_map.get("OPENCODE_WORKING_MODEL").map(String::as_str),
            Some("qwen3.8-omni-flash")
        );
        assert_eq!(
            env_map.get("OPENCODE_VOICE_THREAD_COMPACT_TOKENS").map(String::as_str),
            Some("160000")
        );
        assert_eq!(
            env_map.get("OPENCODE_VOICE_THREAD_COMPACT_TURNS").map(String::as_str),
            Some("40")
        );
        assert_eq!(
            env_map.get("OPENCODE_VOICE_THREAD_ROTATE_MAX_TOKENS").map(String::as_str),
            Some("320000")
        );
        assert_eq!(
            env_map.get("OPENCODE_VOICE_THREAD_ROTATE_MAX_TURNS").map(String::as_str),
            Some("100")
        );
        assert_eq!(
            env_map.get("OPENCODE_VOICE_THREAD_ROTATE_IDLE_SEC").map(String::as_str),
            Some("600")
        );
        assert_eq!(
            env_map.get("OPENCODE_VOICE_THREAD_ROTATE_SOFT_TOKENS").map(String::as_str),
            Some("60000")
        );
        assert_eq!(
            env_map.get("OPENCODE_VOICE_THREAD_ROTATE_SOFT_TURNS").map(String::as_str),
            Some("12")
        );
        assert_eq!(
            env_map.get("OPENCODE_VOICE_THREAD_STALE_IDLE_HOURS").map(String::as_str),
            Some("4")
        );
        assert_eq!(
            env_map.get("ENGRAM_DB_PATH").map(String::as_str),
            Some("/var/lib/engram/data/engram.db")
        );
        assert_eq!(
            env_map.get("MEMORY_HISTORY_RETENTION_DAYS").map(String::as_str),
            Some("365")
        );
        assert_eq!(
            env_map.get("MEMORY_OBSIDIAN_HISTORY_ENABLED").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env_map.get("MEMORY_CONSOLIDATE_IDLE_SEC").map(String::as_str),
            Some("60")
        );
        assert_eq!(
            env_map.get("MEMORY_CONSOLIDATE_MAX_TURNS").map(String::as_str),
            Some("12")
        );
        // Empty URLs in example YAML must not shadow topology defaults
        assert!(!env_map.contains_key("BARK_SERVER_URL"));
        assert!(!env_map.contains_key("ML_WORKER_URL"));
        assert!(!env_map.contains_key("MUSIC_ASSISTANT_URL"));
    }

    #[test]
    fn unmigrated_codex_section_returns_actionable_error() {
        let legacy_yaml = r#"
codex:
  transport: "stdio"
  working_model: "gpt-6.3-astra"
"#;
        let err = YamlConfig::parse_str(legacy_yaml).unwrap_err().to_string();
        assert!(err.contains("./engram configure"), "got: {err}");
        assert!(err.contains("opencode:"), "got: {err}");
    }

    #[test]
    fn strict_schema_rejects_unknown_fields() {
        let bad_yaml = r#"
notifications:
  bark:
    devic_key: "typo-here"
"#;
        let err = YamlConfig::parse_str(bad_yaml).unwrap_err();
        assert!(err.to_string().contains("unknown field"));
    }

    #[test]
    fn precedence_topology_yaml_os_and_linux_host_net() {
        let dir = tempfile::tempdir().unwrap();
        let yaml_path = dir.path().join("engram.yaml");

        fs::write(
            &yaml_path,
            r#"
station:
  ip: "192.0.2.20"
server:
  log_level: "DEBUG"
  web:
    public_port: 80
    public_url: "http://engram.lan/"
    admin_token: "yaml-secret-token"
notifications:
  bark:
    server_url: ""
    public_hosts:
      - "bark.engram.lan"
      - "push.home"
    device_key: "from-yaml"
"#,
        )
        .unwrap();

        let mut os_env = HashMap::new();
        os_env.insert("ENGRAM_CONFIG".to_string(), yaml_path.display().to_string());
        os_env.insert("ENGRAM_LINUX_HOST_NET".to_string(), "1".to_string());
        os_env.insert(
            "ENGRAM_DEFAULT_BARK_SERVER_URL".to_string(),
            "http://127.0.0.1:8085".to_string(),
        );
        os_env.insert(
            "ENGRAM_DEFAULT_ENGRAM_ADMIN_HOST".to_string(),
            "0.0.0.0".to_string(),
        );
        // Empty OS placeholder must NOT overwrite YAML value
        os_env.insert("BARK_DEVICE_KEY".to_string(), "".to_string());
        // Explicit non-empty OS env DOES override YAML
        os_env.insert("ENGRAM_LOG_LEVEL".to_string(), "ERROR".to_string());

        let (merged, loaded) = build_merged_env_map(&os_env).unwrap();
        assert_eq!(loaded.as_deref(), Some(yaml_path.as_path()));

        let app = AppConfig::load_from_map(&merged);
        assert_eq!(app.station.ip.expose(), "192.0.2.20");
        assert_eq!(app.bark.device_key.expose(), "from-yaml");
        assert_eq!(
            app.bark.public_hosts,
            vec!["bark.engram.lan".to_string(), "push.home".to_string()]
        );
        // Empty YAML string keeps topology default
        assert_eq!(app.bark.server_url, "http://127.0.0.1:8085");
        // Explicit OS env overrides YAML
        assert_eq!(app.server.log_level, "ERROR");
        // Linux host-net propagates public_port=80 to admin_port and internal URL
        assert_eq!(app.server.admin_host, "0.0.0.0");
        assert_eq!(app.server.admin_port, 80);
        assert_eq!(app.server.admin_public_port, 80);
        assert_eq!(
            merged.get("ENGRAM_CORE_INTERNAL_URL").map(String::as_str),
            Some("http://127.0.0.1:80")
        );
        assert_eq!(
            app.server.admin_ui_public_url().as_deref(),
            Some("http://engram.lan/")
        );

        let child_env = collect_opencode_child_env(&merged);
        assert_eq!(
            child_env.get("ENGRAM_ADMIN_TOKEN").map(String::as_str),
            Some("yaml-secret-token")
        );
    }

    #[test]
    fn os_env_opencode_auth_aliases_override_yaml() {
        let dir = tempfile::tempdir().unwrap();
        let yaml_path = dir.path().join("engram.yaml");
        fs::write(
            &yaml_path,
            r#"
opencode:
  api_key: "yaml-api-key"
  server_password: "yaml-server-password"
"#,
        )
        .unwrap();

        let base_env = |extra: &[(&str, &str)]| {
            let mut env = HashMap::new();
            env.insert("ENGRAM_CONFIG".to_string(), yaml_path.display().to_string());
            for (k, v) in extra {
                env.insert((*k).to_string(), (*v).to_string());
            }
            let (merged, _) = build_merged_env_map(&env).unwrap();
            AppConfig::load_from_map(&merged)
        };

        // OPENCODE_PROVIDER_API_KEY in OS env overrides YAML opencode.api_key
        let app = base_env(&[("OPENCODE_PROVIDER_API_KEY", "os-provider-key")]);
        assert_eq!(app.opencode.api_key.expose(), "os-provider-key");
        assert_eq!(app.opencode.server_password.expose(), "yaml-server-password");

        // DASHSCOPE_API_KEY in OS env overrides YAML opencode.api_key
        let app = base_env(&[("DASHSCOPE_API_KEY", "os-dashscope-key")]);
        assert_eq!(app.opencode.api_key.expose(), "os-dashscope-key");

        // OPENCODE_PASSWORD in OS env overrides YAML opencode.server_password
        let app = base_env(&[("OPENCODE_PASSWORD", "os-password")]);
        assert_eq!(app.opencode.server_password.expose(), "os-password");
        assert_eq!(app.opencode.api_key.expose(), "yaml-api-key");

        // Empty OS placeholders must NOT shadow YAML values
        let app = base_env(&[
            ("OPENCODE_PROVIDER_API_KEY", ""),
            ("DASHSCOPE_API_KEY", "   "),
            ("OPENCODE_PASSWORD", ""),
        ]);
        assert_eq!(app.opencode.api_key.expose(), "yaml-api-key");
        assert_eq!(app.opencode.server_password.expose(), "yaml-server-password");
    }

    #[test]
    fn update_yaml_credentials_updates_inserts_clears_and_preserves_comments() {
        let dir = tempfile::tempdir().unwrap();
        let yaml_path = dir.path().join("engram.yaml");
        fs::write(
            &yaml_path,
            r#"# top comment
station:
  ip: "192.0.2.10" # station ip comment
voice:
  pipeline_mode: "local"
  realtime:
    voice: "Tina"
opencode:
  api_key: ""
  workspace_id: ""
  working_model: "qwen3.8-omni-flash"
"#,
        )
        .unwrap();

        update_yaml_credentials(
            &yaml_path,
            &YamlCredentialsPatch {
                opencode_api_key: Some("sk-open-\"quoted\"#1".to_string()),
                alibaba_api_key: Some("sk-ali-secret:42".to_string()),
                workspace_id: Some("ws-prod-1".to_string()),
            },
        )
        .unwrap();

        let raw = fs::read_to_string(&yaml_path).unwrap();
        assert!(raw.contains("# top comment"));
        assert!(raw.contains("ip: \"192.0.2.10\" # station ip comment"));
        assert!(raw.contains("voice: \"Tina\""));
        assert!(raw.contains("working_model: \"qwen3.8-omni-flash\""));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&yaml_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let parsed = YamlConfig::load_file(&yaml_path).unwrap();
        let env = parsed.to_env_map();
        assert_eq!(
            env.get("OPENCODE_API_KEY").map(String::as_str),
            Some("sk-open-\"quoted\"#1")
        );
        assert_eq!(
            env.get("REALTIME_API_KEY").map(String::as_str),
            Some("sk-ali-secret:42")
        );
        assert_eq!(
            env.get("OPENCODE_WORKSPACE_ID").map(String::as_str),
            Some("ws-prod-1")
        );

        // Clearing only alibaba_api_key must leave opencode.api_key and workspace_id untouched
        update_yaml_credentials(
            &yaml_path,
            &YamlCredentialsPatch {
                opencode_api_key: None,
                alibaba_api_key: Some(String::new()),
                workspace_id: None,
            },
        )
        .unwrap();
        let parsed2 = YamlConfig::load_file(&yaml_path).unwrap();
        let env2 = parsed2.to_env_map();
        assert_eq!(
            env2.get("OPENCODE_API_KEY").map(String::as_str),
            Some("sk-open-\"quoted\"#1")
        );
        assert!(!env2.contains_key("REALTIME_API_KEY"));
        assert_eq!(
            env2.get("OPENCODE_WORKSPACE_ID").map(String::as_str),
            Some("ws-prod-1")
        );

        // Inserting into a minimal YAML that lacks both voice and opencode sections
        let minimal_path = dir.path().join("minimal.yaml");
        fs::write(&minimal_path, "station:\n  mock_mode: true\n").unwrap();
        update_yaml_credentials(
            &minimal_path,
            &YamlCredentialsPatch {
                opencode_api_key: Some("sk-min-oc".to_string()),
                alibaba_api_key: Some("sk-min-ali".to_string()),
                workspace_id: Some("ws-min".to_string()),
            },
        )
        .unwrap();
        let min_env = YamlConfig::load_file(&minimal_path).unwrap().to_env_map();
        assert_eq!(min_env.get("OPENCODE_API_KEY").map(String::as_str), Some("sk-min-oc"));
        assert_eq!(min_env.get("REALTIME_API_KEY").map(String::as_str), Some("sk-min-ali"));
        assert_eq!(min_env.get("OPENCODE_WORKSPACE_ID").map(String::as_str), Some("ws-min"));
    }

    #[test]
    fn update_yaml_voice_local_settings_updates_inserts_and_preserves_comments() {
        let dir = tempfile::tempdir().unwrap();
        let yaml_path = dir.path().join("engram.yaml");
        fs::write(
            &yaml_path,
            r#"# top comment
station:
  ip: "192.0.2.10" # keep station comment
voice:
  pipeline_mode: "local"
  vad:
    threshold: 0.5
    min_speech_ms: 150
  tts:
    engine: "supertonic"
    voice: "F1"
    speed: 1.05
    steps: 5
  realtime:
    voice: "Tina"
opencode:
  working_model: "qwen3.8-omni-flash"
"#,
        )
        .unwrap();

        update_yaml_voice_local_settings(
            &yaml_path,
            &YamlVoiceLocalPatch {
                vad_threshold: Some(0.6500000000000001),
                vad_min_speech_ms: Some(200),
                vad_silence_end_ms: Some(900),
                vad_no_speech_timeout_sec: Some(8.0),
                vad_max_utterance_sec: Some(60.0),
                stt_engine: Some("faster_whisper".to_string()),
                stt_model: Some("small".to_string()),
                stt_quantization: Some("none".to_string()),
                tts_engine: Some("supertonic".to_string()),
                tts_voice: Some("M3".to_string()),
                tts_speaker: Some("kseniya".to_string()),
                tts_speed: Some(1.2),
                tts_steps: Some(10),
                tts_sample_rate: Some(44100),
                tts_normalization: Some("chat_and_tts".to_string()),
                tts_chunker_min_first_chars: Some(42),
                tts_chunker_min_first_words: Some(6),
                tts_chunker_min_next_chars: Some(24),
                tts_chunker_clause_split_chars: Some(120),
                tts_chunker_short_message_max_chars: Some(90),
                tts_silence_threshold: Some(0.012),
                tts_silence_lead_pad_ms: Some(15),
                tts_silence_trail_pad_ms: Some(30),
                tts_silence_fade_ms: Some(8),
            },
        )
        .unwrap();

        let raw = fs::read_to_string(&yaml_path).unwrap();
        assert!(raw.contains("# top comment"));
        assert!(raw.contains("ip: \"192.0.2.10\" # keep station comment"));
        assert!(raw.contains("voice: \"Tina\""));
        assert!(raw.contains("working_model: \"qwen3.8-omni-flash\""));
        assert!(raw.contains("threshold: 0.65\n"));

        let env = YamlConfig::load_file(&yaml_path).unwrap().to_env_map();
        assert_eq!(env.get("VAD_THRESHOLD").map(String::as_str), Some("0.65"));
        assert_eq!(env.get("VAD_MIN_SPEECH_MS").map(String::as_str), Some("200"));
        assert_eq!(env.get("VAD_SILENCE_END_MS").map(String::as_str), Some("900"));
        assert_eq!(env.get("VAD_NO_SPEECH_TIMEOUT_SEC").map(String::as_str), Some("8"));
        assert_eq!(env.get("VAD_MAX_UTTERANCE_SEC").map(String::as_str), Some("60"));
        assert_eq!(env.get("STT_ENGINE").map(String::as_str), Some("faster_whisper"));
        assert_eq!(env.get("STT_MODEL").map(String::as_str), Some("small"));
        assert_eq!(env.get("STT_QUANTIZATION").map(String::as_str), Some("none"));
        assert_eq!(env.get("TTS_ENGINE").map(String::as_str), Some("supertonic"));
        assert_eq!(env.get("TTS_VOICE").map(String::as_str), Some("M3"));
        assert_eq!(env.get("TTS_SPEAKER").map(String::as_str), Some("kseniya"));
        assert_eq!(env.get("TTS_SPEED").map(String::as_str), Some("1.2"));
        assert_eq!(env.get("TTS_SUPERTONIC_STEPS").map(String::as_str), Some("10"));
        assert_eq!(env.get("TTS_SAMPLE_RATE").map(String::as_str), Some("44100"));
        assert_eq!(
            env.get("TTS_NORMALIZATION").map(String::as_str),
            Some("chat_and_tts")
        );
        assert_eq!(
            env.get("TTS_CHUNKER_MIN_FIRST_CHARS").map(String::as_str),
            Some("42")
        );
        assert_eq!(
            env.get("TTS_CHUNKER_MIN_FIRST_WORDS").map(String::as_str),
            Some("6")
        );
        assert_eq!(
            env.get("TTS_CHUNKER_MIN_NEXT_CHARS").map(String::as_str),
            Some("24")
        );
        assert_eq!(
            env.get("TTS_CHUNKER_CLAUSE_SPLIT_CHARS").map(String::as_str),
            Some("120")
        );
        assert_eq!(
            env.get("TTS_CHUNKER_SHORT_MESSAGE_MAX_CHARS").map(String::as_str),
            Some("90")
        );

        // Updating a single chunker field in-place preserves sibling chunker fields
        update_yaml_voice_local_settings(
            &yaml_path,
            &YamlVoiceLocalPatch {
                tts_chunker_min_first_words: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        let env2 = YamlConfig::load_file(&yaml_path).unwrap().to_env_map();
        assert_eq!(
            env2.get("TTS_CHUNKER_MIN_FIRST_CHARS").map(String::as_str),
            Some("42")
        );
        assert_eq!(
            env2.get("TTS_CHUNKER_MIN_FIRST_WORDS").map(String::as_str),
            Some("2")
        );
    }

    #[test]
    fn update_yaml_realtime_output_gain_updates_inserts_and_preserves_comments() {
        let dir = tempfile::tempdir().unwrap();
        let yaml_path = dir.path().join("engram.yaml");
        fs::write(
            &yaml_path,
            r#"# top comment
voice:
  pipeline_mode: "realtime"
  realtime:
    voice: "Tina"
    output_gain: 3.0
"#,
        )
        .unwrap();

        update_yaml_realtime_output_gain(&yaml_path, 5.2).unwrap();
        let raw = fs::read_to_string(&yaml_path).unwrap();
        assert!(raw.contains("# top comment"));
        assert!(raw.contains("voice: \"Tina\""));
        assert!(raw.contains("output_gain: 5.2\n"));
        let env = YamlConfig::load_file(&yaml_path).unwrap().to_env_map();
        assert_eq!(env.get("REALTIME_OUTPUT_GAIN").map(String::as_str), Some("5.2"));

        // Inserting when voice.realtime section does not exist yet
        let minimal_path = dir.path().join("minimal.yaml");
        fs::write(&minimal_path, "station:\n  mock_mode: true\n").unwrap();
        update_yaml_realtime_output_gain(&minimal_path, 4.0).unwrap();
        let min_env = YamlConfig::load_file(&minimal_path).unwrap().to_env_map();
        assert_eq!(
            min_env.get("REALTIME_OUTPUT_GAIN").map(String::as_str),
            Some("4")
        );
    }

    #[test]
    fn agent_browser_yaml_fallback_and_browser_bridge_gpu_validation() {
        // Legacy playwright_cli_enabled still parses under deny_unknown_fields and maps to AGENT_BROWSER_ENABLED
        let legacy = YamlConfig::parse_str("opencode:\n  playwright_cli_enabled: false\n")
            .expect("legacy playwright_cli_enabled must remain accepted");
        assert_eq!(
            legacy.to_env_map().get("AGENT_BROWSER_ENABLED").map(String::as_str),
            Some("false")
        );

        // Explicit agent_browser_enabled wins over deprecated playwright_cli_enabled
        let both = YamlConfig::parse_str(
            "opencode:\n  agent_browser_enabled: true\n  playwright_cli_enabled: false\n",
        )
        .unwrap();
        assert_eq!(
            both.to_env_map().get("AGENT_BROWSER_ENABLED").map(String::as_str),
            Some("true")
        );

        // Valid browser_bridge gpu/shm_size/cast_encoder values
        let valid_br = YamlConfig::parse_str(
            r#"
media:
  browser_bridge:
    gpu: "enabled"
    shm_size: "2g"
    cast_encoder: "vaapi"
"#,
        )
        .unwrap();
        let env = valid_br.to_env_map();
        assert_eq!(env.get("BROWSER_GPU").map(String::as_str), Some("enabled"));
        assert_eq!(env.get("BROWSER_SHM_SIZE").map(String::as_str), Some("2g"));
        assert_eq!(
            env.get("BROWSER_CAST_ENCODER").map(String::as_str),
            Some("vaapi")
        );

        // Invalid gpu or cast_encoder rejected
        assert!(YamlConfig::parse_str("media:\n  browser_bridge:\n    gpu: \"cuda\"\n").is_err());
        assert!(
            YamlConfig::parse_str("media:\n  browser_bridge:\n    cast_encoder: \"nvenc\"\n")
                .is_err()
        );
    }
}
