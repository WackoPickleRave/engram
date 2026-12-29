use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex, Notify};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::opencode::client::{OpenCodeClient, PromptDelivery, PromptOptions};
use crate::state::ThinkingStepKind;

pub const REALTIME_INPUT_SAMPLE_RATE: u32 = 16_000;
pub const REALTIME_STREAM_SAMPLE_RATE: u32 = 24_000;
pub const NON_SILENCE_PEAK_THRESHOLD: u16 = 50;
pub const DEFAULT_NOISE_GATE_PEAK: u16 = 55;
pub const MAX_CONNECT_AUDIO_BUFFER_SAMPLES_16K: usize = 48_000; // 3.0 s @ 16 kHz
pub const CONNECT_LEADING_SILENCE_PREROLL_SAMPLES_16K: usize = 4_000; // 250 ms @ 16 kHz
pub const DEFAULT_WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(7);

const AGC_HOLD_SAMPLES_16K: usize = 7_200; // 450 ms @ 16 kHz
const WS_AUDIO_FLUSH_CHUNK_SAMPLES_16K: usize = 1_600; // 100 ms @ 16 kHz (3200 bytes)
const DELEGATION_TIMEOUT: Duration = Duration::from_secs(120);
const DELEGATION_TOOL_NAME: &str = "ask_engram_agent";

/// Events emitted by an active Qwen 3.8 Omni Realtime WebSocket session.
#[derive(Debug, Clone)]
pub enum RealtimeEvent {
    Connected,
    UserTranscriptDelta(String),
    UserTranscriptDone(String),
    AssistantTranscriptDelta(String),
    AssistantTranscriptDone(String),
    AssistantAudioChunk { pcm16_24k: Vec<u8>, peak: u16 },
    AssistantTurnDone(String),
    DelegationStarted { step_id: String },
    DelegationFailed { step_id: String },
    StepStarted {
        step_id: String,
        kind: ThinkingStepKind,
        label: String,
        detail: Option<String>,
    },
    StepCompleted {
        step_id: String,
        kind: ThinkingStepKind,
        label: String,
        detail: Option<String>,
        is_failed: bool,
    },
    ReasoningDelta(String),
    Error(String),
    Closed(Option<String>),
}

/// Convert little-endian PCM16 bytes into signed 16-bit samples.
pub fn pcm16_le_bytes_to_i16(bytes: &[u8]) -> Vec<i16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| i16::from_le_bytes(c))
        .collect()
}

/// Convert signed 16-bit samples into little-endian PCM16 bytes.
pub fn i16_to_pcm16_le_bytes(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Apply soft-limited gain to a PCM16 sample: linear up to 0.90 full-scale,
/// then smooth `tanh` compression towards a 0.99 full-scale ceiling without harsh clipping.
pub fn apply_soft_gain(sample: i16, gain: f32) -> i16 {
    const KNEE: f32 = 0.90;
    const CEILING: f32 = 0.99;
    const HEADROOM: f32 = CEILING - KNEE;
    let x = (sample as f32 / 32768.0) * gain;
    if !x.is_finite() {
        return 0;
    }
    let abs_x = x.abs();
    let y = if abs_x <= KNEE {
        x
    } else {
        let excess = abs_x - KNEE;
        let compressed = KNEE + HEADROOM * (excess / HEADROOM).tanh();
        x.signum() * compressed
    };
    (y * 32767.0).round().clamp(-32768.0, 32767.0) as i16
}

/// Apply soft output gain to 24 kHz mono PCM16 bytes while returning the pre-gain raw peak
/// so comfort noise does not falsely open a playback stream.
pub fn apply_output_gain_24k(pcm16_24k: &[u8], output_gain: f32) -> (Vec<u8>, u16) {
    let mut samples = pcm16_le_bytes_to_i16(pcm16_24k);
    let raw_peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    let gain = if output_gain.is_finite() {
        output_gain.clamp(0.5, 10.0)
    } else {
        1.0
    };
    if (gain - 1.0).abs() > f32::EPSILON {
        for sample in &mut samples {
            *sample = apply_soft_gain(*sample, gain);
        }
    }
    (i16_to_pcm16_le_bytes(&samples), raw_peak)
}

/// Map `voice.realtime.output_gain` (`0.5..=10.0`, default `3.0`) onto a soft-limited local TTS
/// gain multiplier where `3.0` equals `1.0×` unity (`0.5` -> `~0.17×`, `10.0` -> `~3.33×`).
///
/// shortcut: reuses `voice.realtime.output_gain` scaled around 3.0x unity for local TTS; split into a separate `voice.tts.output_gain` key if users need independent Realtime vs local TTS gain
pub fn local_tts_gain_from_output_gain(output_gain: f32) -> f32 {
    let sanitized = crate::config::sanitize_realtime_output_gain(f64::from(output_gain));
    sanitized / crate::config::DEFAULT_REALTIME_OUTPUT_GAIN
}

/// Target active-speech RMS for local TTS (`-18.0 dBFS` ≈ `0.12589` full-scale).
pub const LOCAL_TTS_TARGET_RMS: f64 = 0.125_892_54;
/// Active-speech sample gate (`-40.0 dBFS` = `0.01` full-scale) so silence/quiet edges
/// do not skew the RMS estimate or get boosted.
pub const LOCAL_TTS_ACTIVE_GATE: f64 = 0.01;
/// Maximum automatic boost (`+9.0 dB` ≈ `2.818×`) so short quiet phrases never pump noise.
pub const LOCAL_TTS_MAX_AUTO_GAIN: f64 = 2.818_382_9;
/// Maximum automatic attenuation (`-6.0 dB` ≈ `0.501×`) for unusually loud TTS engines.
pub const LOCAL_TTS_MIN_AUTO_GAIN: f64 = 0.501_187_2;

/// Compute active-speech RMS over samples with `|sample| >= LOCAL_TTS_ACTIVE_GATE`,
/// returning `None` for empty, all-silent, or sub-gate chunks.
pub fn active_speech_rms(pcm16: &[u8]) -> Option<f64> {
    if pcm16.len() < 2 {
        return None;
    }
    let mut sum_sq = 0.0_f64;
    let mut active_count = 0_usize;
    for &chunk in pcm16.as_chunks::<2>().0 {
        let s = i16::from_le_bytes(chunk) as f64 / 32768.0;
        if s.abs() >= LOCAL_TTS_ACTIVE_GATE {
            sum_sq += s * s;
            active_count += 1;
        }
    }
    if active_count == 0 {
        return None;
    }
    let rms = (sum_sq / active_count as f64).sqrt();
    (rms.is_finite() && rms > 0.0).then_some(rms)
}

/// Leaky-integrator retention factor for cross-chunk local TTS RMS smoothing (`prev * 0.7 + target * 0.3`).
pub const LOCAL_TTS_GAIN_SMOOTH_PREV_WEIGHT: f32 = 0.7;

/// Normalize local TTS active-speech RMS toward `-18.0 dBFS` (capped at `+9.0 dB` boost /
/// `-6.0 dB` attenuation), optionally smoothing auto-gain across chunks of one utterance
/// via a leaky integrator (`prev * 0.7 + target * 0.3`), then apply the user's `output_gain`
/// trim (`3.0` = `0 dB` unity) through the `0.90` soft-knee limiter.
///
/// Initialize `*prev_auto_gain = None` at the start of an utterance (Chunk 0 latches `target`
/// directly; subsequent chunks smooth from the previous auto-gain).
pub fn normalize_local_tts_pcm16_smoothed_in_place(
    pcm16: &mut [u8],
    output_gain: f32,
    prev_auto_gain: Option<&mut Option<f32>>,
) {
    if pcm16.len() < 2 {
        return;
    }
    let auto_gain = match active_speech_rms(pcm16) {
        Some(rms) => {
            let target =
                (LOCAL_TTS_TARGET_RMS / rms).clamp(LOCAL_TTS_MIN_AUTO_GAIN, LOCAL_TTS_MAX_AUTO_GAIN)
                    as f32;
            match prev_auto_gain {
                Some(prev) => {
                    let smoothed = match *prev {
                        Some(p) if p.is_finite() => {
                            p * LOCAL_TTS_GAIN_SMOOTH_PREV_WEIGHT
                                + target * (1.0 - LOCAL_TTS_GAIN_SMOOTH_PREV_WEIGHT)
                        }
                        _ => target,
                    };
                    *prev = Some(smoothed);
                    smoothed
                }
                None => target,
            }
        }
        None => 1.0,
    };
    let user_trim = local_tts_gain_from_output_gain(output_gain);
    let total_gain = auto_gain * user_trim;
    if total_gain.is_finite() {
        apply_pcm16_soft_gain_in_place(pcm16, total_gain);
    }
}

/// Normalize a standalone local TTS chunk without cross-chunk gain history.
pub fn normalize_local_tts_pcm16_in_place(pcm16: &mut [u8], output_gain: f32) {
    normalize_local_tts_pcm16_smoothed_in_place(pcm16, output_gain, None);
}

/// Apply soft-limited gain in-place to little-endian mono PCM16 bytes at any sample rate.
pub fn apply_pcm16_soft_gain_in_place(pcm16: &mut [u8], gain: f32) {
    if pcm16.len() < 2 || !gain.is_finite() || (gain - 1.0).abs() <= 1e-4 {
        return;
    }
    for chunk in pcm16.as_chunks_mut::<2>().0 {
        let sample = i16::from_le_bytes(*chunk);
        *chunk = apply_soft_gain(sample, gain).to_le_bytes();
    }
}

/// Conditions 16 kHz mono PCM16 input with base gain, Station-2 AGC with 450 ms hold,
/// noise gate, soft `tanh` limiter, `bypass_agc` toggle, and pre-connect rolling buffer.
pub struct Pcm16InputConditioner {
    pending_16k: VecDeque<i16>,
    input_gain: f32,
    agc_max_gain: f32,
    current_gain: f32,
    noise_gate_peak: u16,
    agc_hold_samples_16k: usize,
    pending_first_speech_16k: Option<usize>,
    bypass_agc: bool,
}

impl Pcm16InputConditioner {
    pub fn new() -> Self {
        Self::with_gain(1.0)
    }

    pub fn with_gain(input_gain: f32) -> Self {
        Self::with_agc(input_gain, 1.0)
    }

    pub fn with_agc(base_gain: f32, agc_max_gain: f32) -> Self {
        Self::with_agc_and_noise_gate(base_gain, agc_max_gain, DEFAULT_NOISE_GATE_PEAK)
    }

    pub fn with_agc_and_noise_gate(
        base_gain: f32,
        agc_max_gain: f32,
        noise_gate_peak: u16,
    ) -> Self {
        let sanitized_base = if base_gain.is_finite() {
            base_gain.clamp(0.5, 8.0)
        } else {
            3.0
        };
        let sanitized_agc_max = if agc_max_gain.is_finite() {
            agc_max_gain.clamp(1.0, 64.0)
        } else {
            48.0
        };
        let sanitized_noise_gate = if noise_gate_peak == 0 {
            DEFAULT_NOISE_GATE_PEAK
        } else {
            noise_gate_peak.clamp(1, 4000)
        };
        Self {
            pending_16k: VecDeque::with_capacity(WS_AUDIO_FLUSH_CHUNK_SAMPLES_16K * 4),
            input_gain: sanitized_base,
            agc_max_gain: sanitized_agc_max,
            current_gain: sanitized_base,
            noise_gate_peak: sanitized_noise_gate,
            agc_hold_samples_16k: 0,
            pending_first_speech_16k: None,
            bypass_agc: false,
        }
    }

    /// Enable or disable Station-2 AGC bypass (true for browser/Web Live Voice mics
    /// that already provide full-scale normalized PCM16 via `getUserMedia`).
    pub fn set_bypass_agc(&mut self, bypass: bool) {
        if self.bypass_agc != bypass {
            self.bypass_agc = bypass;
            self.agc_hold_samples_16k = 0;
            self.current_gain = if bypass { 1.0 } else { self.input_gain };
        }
    }

    pub fn is_bypass_agc(&self) -> bool {
        self.bypass_agc
    }

    pub fn input_gain(&self) -> f32 {
        self.input_gain
    }

    pub fn agc_max_gain(&self) -> f32 {
        self.agc_max_gain
    }

    pub fn current_gain(&self) -> f32 {
        self.current_gain
    }

    pub fn noise_gate_peak(&self) -> u16 {
        self.noise_gate_peak
    }

    pub fn pending_samples_len(&self) -> usize {
        self.pending_16k.len()
    }

    /// Keep at most `max_samples_16k` newest samples in `pending_16k`, dropping older ones.
    pub fn trim_pending_to_max_samples(&mut self, max_samples_16k: usize) -> usize {
        if self.pending_16k.len() <= max_samples_16k {
            return 0;
        }
        let drop_count = self.pending_16k.len() - max_samples_16k;
        self.pending_16k.drain(..drop_count);
        if let Some(idx) = self.pending_first_speech_16k {
            self.pending_first_speech_16k = Some(idx.saturating_sub(drop_count));
        }
        drop_count
    }

    /// Trim leading silence below `noise_gate_peak` from `pending_16k`, preserving up to
    /// `pre_roll_samples_16k` before the first speech frame (or keeping the newest tail if silent).
    pub fn trim_leading_silence(&mut self, pre_roll_samples_16k: usize) -> usize {
        if self.pending_16k.len() <= pre_roll_samples_16k {
            return 0;
        }
        let drop_count = match self.pending_first_speech_16k {
            Some(idx) => idx.saturating_sub(pre_roll_samples_16k),
            None => self.pending_16k.len().saturating_sub(pre_roll_samples_16k),
        };
        if drop_count > 0 {
            self.pending_16k.drain(..drop_count);
            if let Some(idx) = self.pending_first_speech_16k {
                self.pending_first_speech_16k = Some(idx.saturating_sub(drop_count));
            }
        }
        drop_count
    }

    pub fn clear_pending(&mut self) {
        self.pending_16k.clear();
        self.pending_first_speech_16k = None;
        self.agc_hold_samples_16k = 0;
        self.current_gain = if self.bypass_agc { 1.0 } else { self.input_gain };
    }

    pub fn push_pcm16_16k(&mut self, pcm16_bytes: &[u8]) {
        const TARGET_PEAK: f32 = 10_000.0;
        const MIN_GAIN: f32 = 1.0;
        let noise_gate_peak = if self.bypass_agc {
            self.noise_gate_peak.max(250)
        } else {
            self.noise_gate_peak
        };
        let hold_consonant_floor = (noise_gate_peak / 2).max(1);

        let samples_16k = pcm16_le_bytes_to_i16(pcm16_bytes);
        if samples_16k.is_empty() {
            return;
        }
        let frame_peak = samples_16k
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);

        if frame_peak >= noise_gate_peak && self.pending_first_speech_16k.is_none() {
            self.pending_first_speech_16k = Some(self.pending_16k.len());
        }

        let effective_gain = if self.bypass_agc {
            1.0
        } else if self.agc_max_gain > 1.0 + f32::EPSILON {
            let max_gain = self.agc_max_gain.max(self.input_gain);
            let base_gain = self.input_gain.clamp(0.5, max_gain);
            let applied_gain = if frame_peak >= noise_gate_peak {
                self.agc_hold_samples_16k = AGC_HOLD_SAMPLES_16K;
                let desired = (TARGET_PEAK / frame_peak as f32).clamp(MIN_GAIN, max_gain);
                let alpha = if desired < self.current_gain { 0.65 } else { 0.70 };
                self.current_gain += alpha * (desired - self.current_gain);
                self.current_gain
            } else if self.agc_hold_samples_16k > 0 {
                self.agc_hold_samples_16k =
                    self.agc_hold_samples_16k.saturating_sub(samples_16k.len());
                if frame_peak >= hold_consonant_floor {
                    self.current_gain
                } else {
                    base_gain
                }
            } else {
                self.current_gain += 0.06 * (base_gain - self.current_gain);
                base_gain
            };
            if frame_peak > 0 {
                applied_gain.min(26_000.0 / frame_peak as f32).max(0.5)
            } else {
                applied_gain
            }
        } else {
            self.input_gain
        };

        let apply_gain = (effective_gain - 1.0).abs() > f32::EPSILON;
        for &raw_sample in &samples_16k {
            let curr = if apply_gain {
                apply_soft_gain(raw_sample, effective_gain)
            } else {
                raw_sample
            };
            self.pending_16k.push_back(curr);
        }
    }

    pub fn pop_chunk_bytes(&mut self, max_samples: usize) -> Option<Vec<u8>> {
        if self.pending_16k.is_empty() || max_samples == 0 {
            return None;
        }
        let n = self.pending_16k.len().min(max_samples);
        let mut out = Vec::with_capacity(n * 2);
        for _ in 0..n {
            if let Some(s) = self.pending_16k.pop_front() {
                out.extend_from_slice(&s.to_le_bytes());
            }
        }
        if let Some(idx) = self.pending_first_speech_16k {
            self.pending_first_speech_16k = if self.pending_16k.is_empty() {
                None
            } else {
                Some(idx.saturating_sub(n))
            };
        }
        Some(out)
    }
}

impl Default for Pcm16InputConditioner {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct RealtimeWsConfig {
    pub ws_url: String,
    pub model: String,
    pub api_key: String,
    pub workspace_id: String,
    pub voice: String,
    pub turn_detection: String,
    pub instructions: String,
    pub input_gain: f32,
    pub agc_max_gain: f32,
    pub noise_gate_peak: u16,
    pub output_gain: f32,
    pub connect_timeout: Duration,
}

impl Default for RealtimeWsConfig {
    fn default() -> Self {
        Self {
            ws_url: String::new(),
            model: crate::config::DEFAULT_REALTIME_MODEL.to_string(),
            api_key: String::new(),
            workspace_id: String::new(),
            voice: crate::config::DEFAULT_REALTIME_VOICE.to_string(),
            turn_detection: crate::config::DEFAULT_REALTIME_TURN_DETECTION.to_string(),
            instructions: String::new(),
            input_gain: 3.0,
            agc_max_gain: 48.0,
            noise_gate_peak: DEFAULT_NOISE_GATE_PEAK,
            output_gain: crate::config::DEFAULT_REALTIME_OUTPUT_GAIN,
            connect_timeout: DEFAULT_WS_CONNECT_TIMEOUT,
        }
    }
}

pub fn build_realtime_ws_url(base_url: &str, model: &str) -> Result<String> {
    let base = base_url.trim();
    if base.is_empty() {
        return Err(anyhow!(
            "Realtime WebSocket URL is empty; configure opencode.workspace_id or voice.realtime.ws_url"
        ));
    }
    let mut parsed = url::Url::parse(base)?;
    let has_model = parsed.query_pairs().any(|(k, _)| k == "model");
    if !has_model {
        let model_clean = if model.trim().is_empty() {
            crate::config::DEFAULT_REALTIME_MODEL
        } else {
            model.trim()
        };
        parsed.query_pairs_mut().append_pair("model", model_clean);
    }
    Ok(parsed.to_string())
}

/// Builds the Qwen 3.8 Omni Realtime `session.update` payload.
/// Intentionally omits `tool_choice`, `enable_search`, and any thinking/reasoning keys
/// because `qwen3.8-omni-flash-realtime` rejects or forbids combining them with `tools`.
pub fn build_session_update_payload(cfg: &RealtimeWsConfig) -> Value {
    let voice = if cfg.voice.trim().is_empty() {
        crate::config::DEFAULT_REALTIME_VOICE
    } else {
        cfg.voice.trim()
    };
    let turn_detection = if cfg.turn_detection.trim().is_empty() {
        crate::config::DEFAULT_REALTIME_TURN_DETECTION
    } else {
        cfg.turn_detection.trim()
    };
    let mut session = serde_json::Map::new();
    session.insert("modalities".to_string(), json!(["text", "audio"]));
    session.insert("voice".to_string(), Value::String(voice.to_string()));
    if !cfg.instructions.trim().is_empty() {
        session.insert(
            "instructions".to_string(),
            Value::String(cfg.instructions.clone()),
        );
    }
    session.insert(
        "audio".to_string(),
        json!({
            "input": {
                "format": {
                    "type": "pcm",
                    "sample_rate": REALTIME_INPUT_SAMPLE_RATE,
                },
                "turn_detection": {
                    "type": turn_detection,
                },
            },
            "output": {
                "voice": voice,
                "format": {
                    "type": "pcm",
                    "sample_rate": REALTIME_STREAM_SAMPLE_RATE,
                },
            },
        }),
    );
    session.insert(
        "tools".to_string(),
        json!([
            {
                "type": "function",
                "function": {
                    "name": DELEGATION_TOOL_NAME,
                    "description": "Delegate tool execution, smart-home/media controls, long-term memory search, web browsing, shell commands, background tasks, or multi-step reasoning to the ENGRAM OpenCode agent.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "request": {
                                "type": "string",
                                "description": "Full user request with all relevant context and parameters."
                            }
                        },
                        "required": ["request"]
                    }
                }
            }
        ]),
    );

    json!({
        "event_id": format!("evt_{}", &Uuid::new_v4().simple().to_string()[..12]),
        "type": "session.update",
        "session": Value::Object(session),
    })
}

enum WsLoopMsg {
    Pcm16(Vec<u8>),
    ClearPending,
    SetBypassAgc(bool),
    SetOutputGain(f32),
    ResponseCancel,
}

struct DelegationDoneMsg {
    call_id: String,
    result: Result<String, String>,
}

/// Direct Qwen 3.8 Omni Realtime WebSocket session (`tokio-tungstenite`) with a single
/// `ask_engram_agent(request: string)` function tool delegating to the persistent OpenCode session.
pub struct RealtimeWsSession {
    session_id: String,
    opencode: Arc<OpenCodeClient>,
    cmd_tx: mpsc::UnboundedSender<WsLoopMsg>,
    event_rx: Mutex<Option<mpsc::UnboundedReceiver<RealtimeEvent>>>,
    stop_notify: Arc<Notify>,
    alive: Arc<AtomicBool>,
    loop_task: Mutex<Option<JoinHandle<()>>>,
}

impl RealtimeWsSession {
    pub async fn start(
        opencode: Arc<OpenCodeClient>,
        session_id: String,
        cfg: RealtimeWsConfig,
    ) -> Result<Self> {
        let full_url = build_realtime_ws_url(&cfg.ws_url, &cfg.model)?;
        let mut req = full_url.clone().into_client_request()?;
        if !cfg.api_key.trim().is_empty() {
            let val = HeaderValue::from_str(&format!("Bearer {}", cfg.api_key.trim()))?;
            req.headers_mut().insert("Authorization", val);
        }
        if !cfg.workspace_id.trim().is_empty() {
            let val = HeaderValue::from_str(cfg.workspace_id.trim())?;
            req.headers_mut().insert("X-DashScope-WorkSpace", val);
        }

        let connect_timeout = if cfg.connect_timeout.is_zero() {
            DEFAULT_WS_CONNECT_TIMEOUT
        } else {
            cfg.connect_timeout
        };
        let (ws_stream, _) = tokio::time::timeout(
            connect_timeout,
            tokio_tungstenite::connect_async(req),
        )
        .await
        .map_err(|_| anyhow!("Timed out connecting to Qwen Realtime WebSocket after {}ms", connect_timeout.as_millis()))??;

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let stop_notify = Arc::new(Notify::new());
        let alive = Arc::new(AtomicBool::new(true));

        let loop_task = tokio::spawn(run_ws_loop(
            session_id.clone(),
            Arc::clone(&opencode),
            cfg,
            ws_stream,
            cmd_rx,
            event_tx,
            Arc::clone(&stop_notify),
            Arc::clone(&alive),
        ));

        Ok(Self {
            session_id,
            opencode,
            cmd_tx,
            event_rx: Mutex::new(Some(event_rx)),
            stop_notify,
            alive,
            loop_task: Mutex::new(Some(loop_task)),
        })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub fn send_pcm16_16k(&self, pcm16: Vec<u8>) -> Result<()> {
        if !self.is_alive() {
            return Err(anyhow!("Realtime WebSocket session is closed"));
        }
        self.cmd_tx
            .send(WsLoopMsg::Pcm16(pcm16))
            .map_err(|_| anyhow!("Realtime WebSocket audio channel closed"))
    }

    pub fn clear_pending_audio(&self) {
        if self.is_alive() {
            let _ = self.cmd_tx.send(WsLoopMsg::ClearPending);
        }
    }

    pub fn set_bypass_agc(&self, bypass: bool) {
        if self.is_alive() {
            let _ = self.cmd_tx.send(WsLoopMsg::SetBypassAgc(bypass));
        }
    }

    pub fn set_output_gain(&self, output_gain: f32) {
        if self.is_alive() {
            let _ = self.cmd_tx.send(WsLoopMsg::SetOutputGain(output_gain));
        }
    }

    /// Sends `{"type": "response.cancel"}` over the Realtime WebSocket and interrupts any active
    /// OpenCode delegation turn.
    pub fn send_response_cancel(&self) -> Result<()> {
        if !self.is_alive() {
            return Err(anyhow!("Realtime WebSocket session is closed"));
        }
        self.cmd_tx
            .send(WsLoopMsg::ResponseCancel)
            .map_err(|_| anyhow!("Realtime WebSocket command channel closed"))
    }

    pub async fn take_event_rx(&self) -> Option<mpsc::UnboundedReceiver<RealtimeEvent>> {
        self.event_rx.lock().await.take()
    }

    pub async fn shutdown(&self) {
        self.alive.store(false, Ordering::SeqCst);
        self.stop_notify.notify_waiters();
        if let Some(handle) = self.loop_task.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        let _ = &self.opencode;
        info!("RealtimeWsSession shut down for session {}", self.session_id);
    }

    /// Create an in-memory stub `RealtimeWsSession` backed by a real `Pcm16InputConditioner`
    /// loop for testing `clear_pending_audio()` and `pending_16k` hygiene on turn boundaries.
    #[doc(hidden)]
    pub fn new_stub_for_test(
        opencode: Arc<OpenCodeClient>,
    ) -> (
        Self,
        mpsc::UnboundedSender<RealtimeEvent>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let stop_notify = Arc::new(Notify::new());
        let alive = Arc::new(AtomicBool::new(true));
        let pending_samples = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let clear_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let stop_bg = Arc::clone(&stop_notify);
        let alive_bg = Arc::clone(&alive);
        let pending_bg = Arc::clone(&pending_samples);
        let clear_bg = Arc::clone(&clear_calls);
        let loop_task = tokio::spawn(async move {
            let mut cond =
                Pcm16InputConditioner::with_agc_and_noise_gate(3.0, 24.0, DEFAULT_NOISE_GATE_PEAK);
            loop {
                tokio::select! {
                    _ = stop_bg.notified() => {
                        while let Ok(msg) = cmd_rx.try_recv() {
                            if matches!(msg, WsLoopMsg::ClearPending) {
                                cond.clear_pending();
                                pending_bg.store(0, Ordering::SeqCst);
                                clear_bg.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                        break;
                    }
                    msg = cmd_rx.recv() => match msg {
                        Some(WsLoopMsg::Pcm16(pcm)) => {
                            cond.push_pcm16_16k(&pcm);
                            pending_bg.store(cond.pending_samples_len(), Ordering::SeqCst);
                        }
                        Some(WsLoopMsg::ClearPending) => {
                            cond.clear_pending();
                            pending_bg.store(0, Ordering::SeqCst);
                            clear_bg.fetch_add(1, Ordering::SeqCst);
                        }
                        Some(WsLoopMsg::SetBypassAgc(bypass)) => {
                            cond.set_bypass_agc(bypass);
                        }
                        Some(WsLoopMsg::SetOutputGain(_)) => {}
                        Some(WsLoopMsg::ResponseCancel) => {}
                        None => break,
                    }
                }
            }
            alive_bg.store(false, Ordering::SeqCst);
        });

        let session = Self {
            session_id: "ses-stub-test".to_string(),
            opencode,
            cmd_tx,
            event_rx: Mutex::new(Some(event_rx)),
            stop_notify,
            alive,
            loop_task: Mutex::new(Some(loop_task)),
        };
        (session, event_tx, pending_samples, clear_calls)
    }
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

#[allow(clippy::too_many_arguments)]
async fn run_ws_loop(
    session_id: String,
    opencode: Arc<OpenCodeClient>,
    cfg: RealtimeWsConfig,
    ws_stream: WsStream,
    mut cmd_rx: mpsc::UnboundedReceiver<WsLoopMsg>,
    event_tx: mpsc::UnboundedSender<RealtimeEvent>,
    stop_notify: Arc<Notify>,
    alive: Arc<AtomicBool>,
) {
    let (mut ws_write, mut ws_read) = ws_stream.split();
    let mut conditioner = Pcm16InputConditioner::with_agc_and_noise_gate(
        cfg.input_gain,
        cfg.agc_max_gain,
        cfg.noise_gate_peak,
    );
    let mut output_gain = cfg.output_gain;
    let b64 = base64::engine::general_purpose::STANDARD;

    let mut session_ready = false;
    let mut assistant_transcript = String::new();
    let mut pending_call_names: HashMap<String, String> = HashMap::new();
    let mut pending_call_args: HashMap<String, String> = HashMap::new();
    let mut handled_calls: HashSet<String> = HashSet::new();
    let mut active_delegation: Option<(String, JoinHandle<()>)> = None;
    let mut response_triggered_tool = false;
    let (deleg_tx, mut deleg_rx) = mpsc::unbounded_channel::<DelegationDoneMsg>();

    let session_created_deadline = Instant::now() + cfg.connect_timeout.max(Duration::from_secs(3));

    loop {
        if !alive.load(Ordering::SeqCst) {
            break;
        }

        if session_ready {
            while let Some(chunk) = conditioner.pop_chunk_bytes(WS_AUDIO_FLUSH_CHUNK_SAMPLES_16K) {
                let frame = json!({
                    "event_id": format!("aud_{}", &Uuid::new_v4().simple().to_string()[..12]),
                    "type": "input_audio_buffer.append",
                    "audio": b64.encode(&chunk),
                });
                if let Err(err) = ws_write.send(WsMessage::Text(frame.to_string().into())).await {
                    let _ = event_tx.send(RealtimeEvent::Error(format!(
                        "Realtime WS audio send failed: {err}"
                    )));
                    alive.store(false, Ordering::SeqCst);
                    break;
                }
            }
        }

        if !alive.load(Ordering::SeqCst) {
            break;
        }

        let wait_created = async {
            if session_ready {
                std::future::pending::<()>().await;
            } else {
                let dur = session_created_deadline.saturating_duration_since(Instant::now());
                tokio::time::sleep(dur).await;
            }
        };

        tokio::select! {
            _ = stop_notify.notified() => {
                if let Some((_, h)) = active_delegation.take() {
                    h.abort();
                    let _ = opencode.interrupt_session(&session_id).await;
                }
                let _ = ws_write.close().await;
                break;
            }
            _ = wait_created => {
                let _ = event_tx.send(RealtimeEvent::Error(
                    "Timed out waiting for Qwen Realtime session.created".to_string()
                ));
                alive.store(false, Ordering::SeqCst);
                break;
            }
            cmd = cmd_rx.recv() => match cmd {
                Some(WsLoopMsg::Pcm16(pcm)) => {
                    conditioner.push_pcm16_16k(&pcm);
                    if !session_ready {
                        conditioner.trim_pending_to_max_samples(MAX_CONNECT_AUDIO_BUFFER_SAMPLES_16K);
                    }
                }
                Some(WsLoopMsg::ClearPending) => {
                    conditioner.clear_pending();
                }
                Some(WsLoopMsg::SetBypassAgc(bypass)) => {
                    conditioner.set_bypass_agc(bypass);
                }
                Some(WsLoopMsg::SetOutputGain(gain)) => {
                    output_gain = crate::config::sanitize_realtime_output_gain(f64::from(gain));
                }
                Some(WsLoopMsg::ResponseCancel) => {
                    let cancel_frame = json!({
                        "event_id": format!("cnl_{}", &Uuid::new_v4().simple().to_string()[..12]),
                        "type": "response.cancel",
                    });
                    if let Err(err) = ws_write.send(WsMessage::Text(cancel_frame.to_string().into())).await {
                        warn!(session_id = %session_id, "Failed to send response.cancel: {err}");
                    }
                    if let Some((call_id, h)) = active_delegation.take() {
                        h.abort();
                        let _ = opencode.interrupt_session(&session_id).await;
                        let _ = event_tx.send(RealtimeEvent::StepCompleted {
                            step_id: call_id,
                            kind: ThinkingStepKind::Tool,
                            label: "Передача в OpenCode".to_string(),
                            detail: Some("Отменено".to_string()),
                            is_failed: true,
                        });
                    }
                }
                None => break,
            },
            Some(done) = deleg_rx.recv() => {
                let is_active_call = active_delegation
                    .as_ref()
                    .is_some_and(|(cid, _)| cid == &done.call_id);
                if !is_active_call {
                    // Superseded or cancelled by barge-in; ignore stale delegation output.
                    continue;
                }
                active_delegation = None;
                let (output_str, failed) = match done.result {
                    Ok(text) => {
                        let clean = if text.trim().is_empty() {
                            "Готово.".to_string()
                        } else {
                            text
                        };
                        (clean, false)
                    }
                    Err(err) => {
                        let _ = event_tx.send(RealtimeEvent::DelegationFailed {
                            step_id: done.call_id.clone(),
                        });
                        (json!({ "error": err }).to_string(), true)
                    }
                };
                let _ = event_tx.send(RealtimeEvent::StepCompleted {
                    step_id: done.call_id.clone(),
                    kind: ThinkingStepKind::Tool,
                    label: "Передача в OpenCode".to_string(),
                    detail: Some(truncate_preview(&output_str, 80)),
                    is_failed: failed,
                });

                let item_create = json!({
                    "event_id": format!("fco_{}", &Uuid::new_v4().simple().to_string()[..12]),
                    "type": "conversation.item.create",
                    "item": {
                        "type": "function_call_output",
                        "call_id": done.call_id,
                        "output": output_str,
                    },
                });
                let resp_create = json!({
                    "event_id": format!("rsp_{}", &Uuid::new_v4().simple().to_string()[..12]),
                    "type": "response.create",
                });
                if let Err(err) = ws_write
                    .send(WsMessage::Text(item_create.to_string().into()))
                    .await
                {
                    let _ = event_tx.send(RealtimeEvent::Error(format!(
                        "Failed to send function_call_output: {err}"
                    )));
                    break;
                }
                if let Err(err) = ws_write
                    .send(WsMessage::Text(resp_create.to_string().into()))
                    .await
                {
                    let _ = event_tx.send(RealtimeEvent::Error(format!(
                        "Failed to send response.create after tool output: {err}"
                    )));
                    break;
                }
            }
            ws_item = ws_read.next() => match ws_item {
                Some(Ok(WsMessage::Text(txt))) => {
                    let Ok(val) = serde_json::from_str::<Value>(txt.as_str()) else {
                        debug!("Ignoring non-JSON text frame from Qwen Realtime WS");
                        continue;
                    };
                    let ev_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    match ev_type {
                        "session.created" => {
                            let update = build_session_update_payload(&cfg);
                            if let Err(err) = ws_write
                                .send(WsMessage::Text(update.to_string().into()))
                                .await
                            {
                                let _ = event_tx.send(RealtimeEvent::Error(format!(
                                    "Failed to send session.update: {err}"
                                )));
                                break;
                            }
                            if !session_ready {
                                session_ready = true;
                                let dropped_silence = conditioner.trim_leading_silence(
                                    CONNECT_LEADING_SILENCE_PREROLL_SAMPLES_16K,
                                );
                                let dropped_excess = conditioner.trim_pending_to_max_samples(
                                    MAX_CONNECT_AUDIO_BUFFER_SAMPLES_16K,
                                );
                                info!(
                                    session_id = %session_id,
                                    buffered_samples_16k = conditioner.pending_samples_len(),
                                    dropped_silence_samples_16k = dropped_silence,
                                    dropped_excess_samples_16k = dropped_excess,
                                    "Qwen Realtime WebSocket session ready"
                                );
                                let _ = event_tx.send(RealtimeEvent::Connected);
                            }
                        }
                        "session.updated" => {
                            debug!(session_id = %session_id, "Qwen Realtime session.updated confirmed");
                        }
                        "conversation.item.input_audio_transcription.delta" => {
                            if let Some(delta) = val.get("delta").and_then(|v| v.as_str()) {
                                if !delta.is_empty() {
                                    let _ = event_tx
                                        .send(RealtimeEvent::UserTranscriptDelta(delta.to_string()));
                                }
                            }
                        }
                        "conversation.item.input_audio_transcription.completed" => {
                            if let Some(transcript) = val.get("transcript").and_then(|v| v.as_str()) {
                                let _ = event_tx.send(RealtimeEvent::UserTranscriptDone(
                                    transcript.to_string(),
                                ));
                            }
                        }
                        "response.audio.delta" | "response.output_audio.delta" => {
                            if let Some(b64_chunk) = val.get("delta").and_then(|v| v.as_str()) {
                                if let Ok(raw_24k) = b64.decode(b64_chunk) {
                                    if !raw_24k.is_empty() {
                                        let (pcm16_24k, peak) =
                                            apply_output_gain_24k(&raw_24k, output_gain);
                                        let _ = event_tx.send(RealtimeEvent::AssistantAudioChunk {
                                            pcm16_24k,
                                            peak,
                                        });
                                    }
                                }
                            }
                        }
                        "response.audio_transcript.delta"
                        | "response.output_audio_transcript.delta"
                        | "response.text.delta"
                        | "response.output_text.delta" => {
                            if let Some(delta) = val.get("delta").and_then(|v| v.as_str()) {
                                if !delta.is_empty() {
                                    assistant_transcript.push_str(delta);
                                    let _ = event_tx.send(RealtimeEvent::AssistantTranscriptDelta(
                                        delta.to_string(),
                                    ));
                                }
                            }
                        }
                        "response.audio_transcript.done"
                        | "response.output_audio_transcript.done"
                        | "response.text.done"
                        | "response.output_text.done" => {
                            let text = val
                                .get("transcript")
                                .or_else(|| val.get("text"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if !text.is_empty() {
                                assistant_transcript = text.to_string();
                                let _ = event_tx.send(RealtimeEvent::AssistantTranscriptDone(
                                    text.to_string(),
                                ));
                            }
                        }
                        "response.output_item.added" => {
                            if let Some(item) = val.get("item") {
                                if item.get("type").and_then(|v| v.as_str()) == Some("function_call") {
                                    let call_id = item
                                        .get("call_id")
                                        .or_else(|| item.get("id"))
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    let name = item
                                        .get("name")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or(DELEGATION_TOOL_NAME)
                                        .to_string();
                                    if !call_id.is_empty() {
                                        pending_call_names.insert(call_id, name);
                                    }
                                }
                            }
                        }
                        "response.function_call_arguments.delta" => {
                            if let (Some(call_id), Some(delta)) = (
                                val.get("call_id")
                                    .or_else(|| val.get("item_id"))
                                    .and_then(|v| v.as_str()),
                                val.get("delta").and_then(|v| v.as_str()),
                            ) {
                                pending_call_args
                                    .entry(call_id.to_string())
                                    .or_default()
                                    .push_str(delta);
                            }
                        }
                        "response.function_call_arguments.done" => {
                            let call_id = val
                                .get("call_id")
                                .or_else(|| val.get("item_id"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let name = val
                                .get("name")
                                .and_then(|v| v.as_str())
                                .map(ToString::to_string)
                                .or_else(|| pending_call_names.remove(&call_id))
                                .unwrap_or_else(|| DELEGATION_TOOL_NAME.to_string());
                            let raw_args = val
                                .get("arguments")
                                .and_then(|v| v.as_str())
                                .map(ToString::to_string)
                                .or_else(|| pending_call_args.remove(&call_id))
                                .unwrap_or_default();
                            if !call_id.is_empty() && handled_calls.insert(call_id.clone()) {
                                response_triggered_tool = true;
                                start_delegation(
                                    &session_id,
                                    &call_id,
                                    &name,
                                    &raw_args,
                                    &opencode,
                                    &event_tx,
                                    &deleg_tx,
                                    &mut active_delegation,
                                )
                                .await;
                            }
                        }
                        "response.output_item.done" => {
                            if let Some(item) = val.get("item") {
                                if item.get("type").and_then(|v| v.as_str()) == Some("function_call") {
                                    let call_id = item
                                        .get("call_id")
                                        .or_else(|| item.get("id"))
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    let name = item
                                        .get("name")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or(DELEGATION_TOOL_NAME)
                                        .to_string();
                                    let raw_args = item
                                        .get("arguments")
                                        .and_then(|v| v.as_str())
                                        .map(ToString::to_string)
                                        .or_else(|| pending_call_args.remove(&call_id))
                                        .unwrap_or_default();
                                    if !call_id.is_empty() && handled_calls.insert(call_id.clone()) {
                                        response_triggered_tool = true;
                                        start_delegation(
                                            &session_id,
                                            &call_id,
                                            &name,
                                            &raw_args,
                                            &opencode,
                                            &event_tx,
                                            &deleg_tx,
                                            &mut active_delegation,
                                        )
                                        .await;
                                    }
                                }
                            }
                        }
                        "response.done" => {
                            let final_text = std::mem::take(&mut assistant_transcript);
                            if !response_triggered_tool {
                                let _ = event_tx.send(RealtimeEvent::AssistantTurnDone(final_text));
                            }
                            response_triggered_tool = false;
                        }
                        "error" => {
                            let msg = val
                                .pointer("/error/message")
                                .or_else(|| val.get("message"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("Unknown Qwen Realtime error");
                            let code = val
                                .pointer("/error/code")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let full_msg = if code.is_empty() {
                                msg.to_string()
                            } else {
                                format!("{code}: {msg}")
                            };
                            let _ = event_tx.send(RealtimeEvent::Error(full_msg));
                        }
                        _ => {}
                    }
                }
                Some(Ok(WsMessage::Ping(payload))) => {
                    let _ = ws_write.send(WsMessage::Pong(payload)).await;
                }
                Some(Ok(WsMessage::Close(frame))) => {
                    let reason = frame.map(|f| f.reason.to_string()).filter(|s| !s.is_empty());
                    let _ = event_tx.send(RealtimeEvent::Closed(reason));
                    break;
                }
                Some(Ok(_)) => {}
                Some(Err(err)) => {
                    let _ = event_tx.send(RealtimeEvent::Error(format!(
                        "Realtime WS read error: {err}"
                    )));
                    break;
                }
                None => {
                    let _ = event_tx.send(RealtimeEvent::Closed(Some("ws_eof".to_string())));
                    break;
                }
            }
        }
    }

    if let Some((_, h)) = active_delegation.take() {
        h.abort();
    }
    alive.store(false, Ordering::SeqCst);
}

#[allow(clippy::too_many_arguments)]
async fn start_delegation(
    session_id: &str,
    call_id: &str,
    tool_name: &str,
    raw_args: &str,
    opencode: &Arc<OpenCodeClient>,
    event_tx: &mpsc::UnboundedSender<RealtimeEvent>,
    deleg_tx: &mpsc::UnboundedSender<DelegationDoneMsg>,
    active_delegation: &mut Option<(String, JoinHandle<()>)>,
) {
    if let Some((_, prev)) = active_delegation.take() {
        prev.abort();
        let _ = opencode.interrupt_session(session_id).await;
    }

    let request_text = parse_delegation_request(raw_args);
    let preview = truncate_preview(&request_text, 80);
    let _ = event_tx.send(RealtimeEvent::DelegationStarted {
        step_id: call_id.to_string(),
    });
    let _ = event_tx.send(RealtimeEvent::StepStarted {
        step_id: call_id.to_string(),
        kind: ThinkingStepKind::Tool,
        label: if tool_name == DELEGATION_TOOL_NAME {
            "Передача в OpenCode".to_string()
        } else {
            format!("Инструмент: {tool_name}")
        },
        detail: (!preview.is_empty()).then_some(preview),
    });

    let oc = Arc::clone(opencode);
    let sid = session_id.to_string();
    let cid = call_id.to_string();
    let tx = deleg_tx.clone();
    let handle = tokio::spawn(async move {
        let res = oc
            .run_prompt_and_collect(
                &sid,
                &request_text,
                PromptOptions {
                    delivery: PromptDelivery::Steer,
                    ..Default::default()
                },
                DELEGATION_TIMEOUT,
            )
            .await
            .map_err(|e| e.to_string());
        let _ = tx.send(DelegationDoneMsg {
            call_id: cid,
            result: res,
        });
    });
    *active_delegation = Some((call_id.to_string(), handle));
}

fn parse_delegation_request(raw_args: &str) -> String {
    let trimmed = raw_args.trim();
    if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
        if let Some(req) = parsed
            .get("request")
            .or_else(|| parsed.get("prompt"))
            .or_else(|| parsed.get("query"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return req.to_string();
        }
    }
    trimmed.to_string()
}

fn truncate_preview(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let head: String = trimmed.chars().take(max_chars).collect();
        format!("{}…", head.trim_end())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::OpenCodeConfig;
    use crate::opencode::client::{InMemoryMockOpenCodeBackend, OpenCodeBackend};
    use tokio::net::TcpListener;

    #[test]
    fn test_session_update_payload_matches_qwen_constraints() {
        let cfg = RealtimeWsConfig {
            ws_url: "wss://ws1.ap-southeast-1.maas.aliyuncs.com/api-ws/v1/realtime".to_string(),
            model: "qwen3.8-omni-flash-realtime".to_string(),
            voice: "Tina".to_string(),
            turn_detection: "semantic_vad".to_string(),
            instructions: "Отвечай кратко.".to_string(),
            ..Default::default()
        };
        let payload = build_session_update_payload(&cfg);
        assert_eq!(payload["type"], "session.update");
        let sess = &payload["session"];
        assert_eq!(sess["modalities"], json!(["text", "audio"]));
        assert_eq!(sess["voice"], "Tina");
        assert_eq!(sess["audio"]["input"]["format"]["sample_rate"], 16_000);
        assert_eq!(sess["audio"]["input"]["turn_detection"]["type"], "semantic_vad");
        assert_eq!(sess["audio"]["output"]["format"]["sample_rate"], 24_000);
        assert_eq!(sess["tools"][0]["function"]["name"], "ask_engram_agent");
        // Forbidden keys for Qwen 3.8 Omni Realtime must be absent.
        assert!(sess.get("tool_choice").is_none());
        assert!(sess.get("enable_search").is_none());
        assert!(sess.get("thinking").is_none());
        assert!(sess.get("reasoning_effort").is_none());
        assert!(sess.get("thinking_budget").is_none());
    }

    #[test]
    fn test_conditioner_agc_hold_bypass_and_preroll_trim() {
        // Quiet Station-2 speech (raw_peak = 113) with 450 ms hold & noise gate
        let mut cond = Pcm16InputConditioner::with_agc_and_noise_gate(3.0, 48.0, 55);
        let quiet_vowel: Vec<i16> = (0..512)
            .map(|i| ((i as f32 * 0.21).sin() * 113.0).round() as i16)
            .collect();
        cond.push_pcm16_16k(&i16_to_pcm16_le_bytes(&quiet_vowel));
        let first_peak = cond
            .pending_16k
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(first_peak >= 3_500, "got {first_peak}");

        // Quiet consonant during 450 ms hold retains boosted AGC gain
        for _ in 0..3 {
            cond.pending_16k.clear();
            cond.push_pcm16_16k(&i16_to_pcm16_le_bytes(&quiet_vowel));
        }
        let steady_gain = cond.current_gain();
        assert!(steady_gain >= 45.0, "got {steady_gain}");

        let consonant: Vec<i16> = (0..512)
            .map(|i| ((i as f32 * 0.31).sin() * 36.0).round() as i16)
            .collect();
        cond.pending_16k.clear();
        cond.push_pcm16_16k(&i16_to_pcm16_le_bytes(&consonant));
        let consonant_peak = cond
            .pending_16k
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(consonant_peak >= 1_400, "got {consonant_peak}");

        // Pre-roll trim: 1.5s room noise + 0.5s speech -> drops ~1.25s leading noise
        let mut preroll = Pcm16InputConditioner::with_agc_and_noise_gate(3.0, 24.0, 55);
        let noise_frame = i16_to_pcm16_le_bytes(
            &(0..320)
                .map(|i| if i % 2 == 0 { 25 } else { -25 })
                .collect::<Vec<_>>(),
        );
        let speech_frame = i16_to_pcm16_le_bytes(
            &(0..320)
                .map(|i| ((i as f32 * 0.21).sin() * 141.0).round() as i16)
                .collect::<Vec<_>>(),
        );
        for _ in 0..75 {
            preroll.push_pcm16_16k(&noise_frame);
        }
        for _ in 0..25 {
            preroll.push_pcm16_16k(&speech_frame);
        }
        let dropped = preroll.trim_leading_silence(CONNECT_LEADING_SILENCE_PREROLL_SAMPLES_16K);
        assert!((19_000..=21_000).contains(&dropped), "dropped={dropped}");
        assert!((11_000..=13_000).contains(&preroll.pending_samples_len()));

        // Bypass AGC passes 1:1 samples
        preroll.clear_pending();
        preroll.set_bypass_agc(true);
        preroll.push_pcm16_16k(&i16_to_pcm16_le_bytes(&[1234, -1234]));
        let popped = preroll.pop_chunk_bytes(2).unwrap();
        assert_eq!(pcm16_le_bytes_to_i16(&popped), vec![1234, -1234]);
    }

    #[tokio::test]
    async fn test_realtime_ws_end_to_end_audio_delegation_and_cancel() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let captured_headers = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let captured_client_msgs = Arc::new(Mutex::new(Vec::<Value>::new()));
        let hdrs_srv = Arc::clone(&captured_headers);
        let msgs_srv = Arc::clone(&captured_client_msgs);

        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_hdr_async(
                stream,
                move |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                      resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    let mut list = Vec::new();
                    for (k, v) in req.headers() {
                        if let Ok(vs) = v.to_str() {
                            list.push((k.as_str().to_ascii_lowercase(), vs.to_string()));
                        }
                    }
                    list.push(("uri".to_string(), req.uri().to_string()));
                    if let Ok(mut g) = hdrs_srv.try_lock() {
                        *g = list;
                    }
                    Ok(resp)
                },
            )
            .await
            .unwrap();
            let (mut write, mut read) = ws.split();

            // 1. Greet with session.created
            write
                .send(WsMessage::Text(
                    json!({ "type": "session.created", "session": { "id": "qwen-s1" } })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();

            // Wait for session.update
            let update_txt = read.next().await.unwrap().unwrap().into_text().unwrap();
            let update_val: Value = serde_json::from_str(&update_txt).unwrap();
            msgs_srv.lock().await.push(update_val);

            // 2. Emit 24 kHz audio chunk + function call asking ENGRAM agent
            let pcm_24k = i16_to_pcm16_le_bytes(&[1000i16; 240]);
            let b64_audio = base64::engine::general_purpose::STANDARD.encode(&pcm_24k);
            write
                .send(WsMessage::Text(
                    json!({ "type": "response.audio.delta", "delta": b64_audio })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            write
                .send(WsMessage::Text(
                    json!({
                        "type": "response.function_call_arguments.done",
                        "call_id": "call-ask-1",
                        "name": "ask_engram_agent",
                        "arguments": "{\"request\":\"Включи свет\"}"
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();

            // Collect client messages until we see response.cancel or close
            while let Some(Ok(msg)) = read.next().await {
                if let WsMessage::Text(t) = msg {
                    if let Ok(v) = serde_json::from_str::<Value>(&t) {
                        let is_cancel =
                            v.get("type").and_then(|x| x.as_str()) == Some("response.cancel");
                        msgs_srv.lock().await.push(v);
                        if is_cancel {
                            break;
                        }
                    }
                } else if matches!(msg, WsMessage::Close(_)) {
                    break;
                }
            }
        });

        let mock_oc = InMemoryMockOpenCodeBackend::new(true);
        mock_oc.set_next_reply("Свет включён.").await;
        let opencode = OpenCodeClient::new(
            OpenCodeConfig::default(),
            None,
            Some(Arc::clone(&mock_oc) as Arc<dyn OpenCodeBackend>),
        );
        opencode.start().await.unwrap();
        let oc_sid = opencode.create_session("", None, None).await.unwrap();

        let rt = RealtimeWsSession::start(
            Arc::clone(&opencode),
            oc_sid.clone(),
            RealtimeWsConfig {
                ws_url: format!("ws://{addr}/api-ws/v1/realtime"),
                model: "qwen3.8-omni-flash-realtime".to_string(),
                api_key: "test-dashscope-key".to_string(),
                workspace_id: "ws-999".to_string(),
                output_gain: 2.0,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let mut rx = rt.take_event_rx().await.unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap(),
            RealtimeEvent::Connected
        ));

        let mut saw_audio = false;
        let mut saw_delegation = false;
        let mut saw_step_done = false;
        for _ in 0..8 {
            if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
                match ev {
                    RealtimeEvent::AssistantAudioChunk { pcm16_24k, peak } => {
                        assert_eq!(pcm16_24k.len(), 480);
                        assert_eq!(peak, 1000);
                        saw_audio = true;
                    }
                    RealtimeEvent::DelegationStarted { step_id } => {
                        assert_eq!(step_id, "call-ask-1");
                        saw_delegation = true;
                    }
                    RealtimeEvent::StepCompleted { is_failed, .. } => {
                        assert!(!is_failed);
                        saw_step_done = true;
                        break;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_audio && saw_delegation && saw_step_done);

        rt.send_response_cancel().unwrap();
        tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .unwrap()
            .unwrap();

        let hdrs = captured_headers.lock().await;
        assert!(hdrs
            .iter()
            .any(|(k, v)| k == "authorization" && v == "Bearer test-dashscope-key"));
        assert!(hdrs
            .iter()
            .any(|(k, v)| k == "x-dashscope-workspace" && v == "ws-999"));
        assert!(hdrs
            .iter()
            .any(|(k, v)| k == "uri" && v.contains("model=qwen3.8-omni-flash-realtime")));

        let msgs = captured_client_msgs.lock().await;
        assert_eq!(msgs[0]["type"], "session.update");
        assert!(msgs
            .iter()
            .any(|m| m["type"] == "conversation.item.create"
                && m["item"]["type"] == "function_call_output"
                && m["item"]["output"] == "Свет включён."));
        assert!(msgs.iter().any(|m| m["type"] == "response.create"));
        assert!(msgs.iter().any(|m| m["type"] == "response.cancel"));

        rt.shutdown().await;
        opencode.stop().await;
    }

    #[test]
    fn test_local_tts_gain_mapping_and_soft_limiter_prevent_harsh_clipping() {
        assert!((local_tts_gain_from_output_gain(3.0) - 1.0).abs() < 1e-6);
        assert!((local_tts_gain_from_output_gain(0.5) - (0.5 / 3.0)).abs() < 1e-6);
        assert!((local_tts_gain_from_output_gain(10.0) - (10.0 / 3.0)).abs() < 1e-6);
        // Non-finite falls back to default 3.0 -> unity 1.0x
        assert!((local_tts_gain_from_output_gain(f32::NAN) - 1.0).abs() < 1e-6);

        let raw_samples = [0_i16, 10_000, -10_000, 20_000, -20_000];
        let raw_bytes = i16_to_pcm16_le_bytes(&raw_samples);

        // Unity leaves PCM bytes bit-exact
        let mut unity = raw_bytes.clone();
        apply_pcm16_soft_gain_in_place(&mut unity, local_tts_gain_from_output_gain(3.0));
        assert_eq!(unity, raw_bytes);

        // Attenuation at 0.5x scales down linearly
        let mut quiet = raw_bytes.clone();
        apply_pcm16_soft_gain_in_place(&mut quiet, local_tts_gain_from_output_gain(0.5));
        let quiet_i16 = pcm16_le_bytes_to_i16(&quiet);
        assert_eq!(quiet_i16[0], 0);
        assert!((1_620..=1_720).contains(&quiet_i16[1]));
        assert_eq!(quiet_i16[2], -quiet_i16[1]);

        // Boost at 10.0x (~3.33x) raises mid-level signal cleanly and preserves ordering
        // without hard-clipping 20k into flat 32767 alongside 10k.
        let mut loud = raw_bytes.clone();
        apply_pcm16_soft_gain_in_place(&mut loud, local_tts_gain_from_output_gain(10.0));
        let loud_i16 = pcm16_le_bytes_to_i16(&loud);
        assert!(loud_i16[1] > 27_000 && loud_i16[1] < 32_767);
        assert!(loud_i16[3] > loud_i16[1] && loud_i16[3] < 32_767);
        assert_eq!(loud_i16[4], -loud_i16[3]);
    }

    #[test]
    fn test_local_tts_rms_normalization_and_trim_edge_cases() {
        let rms_dbfs = |pcm: &[u8]| -> f64 {
            let rms = active_speech_rms(pcm).expect("expected active speech");
            20.0 * rms.log10()
        };
        let peak_of = |pcm: &[u8]| -> u16 {
            pcm16_le_bytes_to_i16(pcm)
                .into_iter()
                .map(|s| s.unsigned_abs())
                .max()
                .unwrap_or(0)
        };

        // 1. Raw quiet speech (~-25.8 dBFS active RMS) surrounded by silence boosts to ~-18.0 dBFS at unity (3.0)
        let mut speech_samples = vec![0_i16; 480]; // 20 ms leading silence
        for i in 0..2400 {
            let s = ((i as f64 * 0.17).sin() * 2376.0).round() as i16; // sine peak 2376 -> RMS ≈ -25.8 dBFS
            speech_samples.push(s);
        }
        speech_samples.extend(std::iter::repeat_n(0_i16, 480)); // 20 ms trailing silence
        let raw_speech = i16_to_pcm16_le_bytes(&speech_samples);
        assert!((rms_dbfs(&raw_speech) - (-25.8)).abs() < 0.6);

        let mut unity = raw_speech.clone();
        normalize_local_tts_pcm16_in_place(&mut unity, 3.0);
        let unity_db = rms_dbfs(&unity);
        assert!(
            (-18.5..=-17.5).contains(&unity_db),
            "expected ~-18 dBFS active RMS at unity, got {unity_db:.2} dBFS"
        );
        assert!(peak_of(&unity) < 32_767);

        // 2. User output_gain trim: 0.5 quieter, 10.0 louder with peak < full-scale (soft-limited)
        let mut quiet = raw_speech.clone();
        normalize_local_tts_pcm16_in_place(&mut quiet, 0.5);
        let quiet_peak = peak_of(&quiet);
        assert!(quiet_peak > 0 && quiet_peak < peak_of(&unity) / 4);

        let mut loud = raw_speech.clone();
        normalize_local_tts_pcm16_in_place(&mut loud, 10.0);
        let loud_db = rms_dbfs(&loud);
        let loud_peak = peak_of(&loud);
        assert!(
            loud_db > unity_db + 5.0,
            "expected 10.0 output_gain to be clearly louder ({loud_db:.2} vs {unity_db:.2})"
        );
        assert!(
            loud_peak < i16::MAX as u16,
            "expected soft-limited peak < full-scale, got {loud_peak}"
        );

        // 3. All-silent, sub-gate noise, and empty chunks pass through safely without NaN/Inf/pumping
        let mut empty: Vec<u8> = Vec::new();
        normalize_local_tts_pcm16_in_place(&mut empty, 3.0);
        assert!(empty.is_empty());

        let mut silent = vec![0_u8; 480];
        normalize_local_tts_pcm16_in_place(&mut silent, 10.0);
        assert!(silent.iter().all(|&b| b == 0));

        let sub_gate_raw = i16_to_pcm16_le_bytes(&[80, -80, 120, -120, 0, 50]);
        let mut sub_gate = sub_gate_raw.clone();
        normalize_local_tts_pcm16_in_place(&mut sub_gate, 3.0);
        assert_eq!(sub_gate, sub_gate_raw, "sub-gate floor must not be auto-boosted");

        // 4. Short quiet chunk caps auto-boost at +9.0 dB so noise is never over-pumped
        let short_quiet_samples: Vec<i16> = (0..120)
            .map(|i| ((i as f64 * 0.25).sin() * 600.0).round() as i16) // ~-37.7 dBFS overall, active samples >= 328
            .collect();
        let short_raw = i16_to_pcm16_le_bytes(&short_quiet_samples);
        let raw_short_rms = active_speech_rms(&short_raw).unwrap();
        let mut short_norm = short_raw.clone();
        normalize_local_tts_pcm16_in_place(&mut short_norm, 3.0);
        let norm_short_rms = active_speech_rms(&short_norm).unwrap();
        let boost_db = 20.0 * (norm_short_rms / raw_short_rms).log10();
        assert!(
            boost_db <= 9.2 && boost_db >= 7.5,
            "expected capped ~+9 dB boost on very quiet short chunk, got {boost_db:.2} dB"
        );
        assert!(peak_of(&short_norm) < i16::MAX as u16);
    }

    #[test]
    fn test_local_tts_cross_chunk_rms_smoothing_ramps_and_resets_between_turns() {
        let make_sine = |amp: f64| -> Vec<u8> {
            let samples: Vec<i16> = (0..2400)
                .map(|i| ((i as f64 * 0.17).sin() * amp).round() as i16)
                .collect();
            i16_to_pcm16_le_bytes(&samples)
        };

        let loud_raw = make_sine(11_000.0); // ~-12.5 dBFS active RMS -> target gain < 1.0
        let quiet_raw = make_sine(2_200.0); // ~-26.5 dBFS active RMS -> target gain > 2.0

        let loud_target = (LOCAL_TTS_TARGET_RMS / active_speech_rms(&loud_raw).unwrap())
            .clamp(LOCAL_TTS_MIN_AUTO_GAIN, LOCAL_TTS_MAX_AUTO_GAIN)
            as f32;
        let quiet_target = (LOCAL_TTS_TARGET_RMS / active_speech_rms(&quiet_raw).unwrap())
            .clamp(LOCAL_TTS_MIN_AUTO_GAIN, LOCAL_TTS_MAX_AUTO_GAIN)
            as f32;
        assert!(loud_target < 0.8 && quiet_target > 2.0);

        // Turn 1: Chunk 0 (loud) latches loud_target; Chunk 1 (quiet) smooths `0.7 * prev + 0.3 * target`.
        let mut prev_gain: Option<f32> = None;
        let mut c0 = loud_raw.clone();
        normalize_local_tts_pcm16_smoothed_in_place(&mut c0, 3.0, Some(&mut prev_gain));
        let g0 = prev_gain.expect("chunk 0 latches gain");
        assert!((g0 - loud_target).abs() < 1e-4);

        let mut c1 = quiet_raw.clone();
        normalize_local_tts_pcm16_smoothed_in_place(&mut c1, 3.0, Some(&mut prev_gain));
        let g1 = prev_gain.expect("chunk 1 updates smoothed gain");
        let expected_g1 = g0 * 0.7 + quiet_target * 0.3;
        assert!((g1 - expected_g1).abs() < 1e-4, "g1={g1} expected={expected_g1}");
        assert!(g1 > g0 && g1 < quiet_target);

        let mut c2 = quiet_raw.clone();
        normalize_local_tts_pcm16_smoothed_in_place(&mut c2, 3.0, Some(&mut prev_gain));
        let g2 = prev_gain.unwrap();
        let expected_g2 = g1 * 0.7 + quiet_target * 0.3;
        assert!((g2 - expected_g2).abs() < 1e-4);
        assert!(g2 > g1 && g2 < quiet_target);

        // Silent chunk in between does not corrupt smoothed gain state.
        let mut silent = vec![0_u8; 480];
        normalize_local_tts_pcm16_smoothed_in_place(&mut silent, 3.0, Some(&mut prev_gain));
        assert_eq!(prev_gain, Some(g2));

        // Turn 2: resetting `prev_gain = None` latches quiet_target immediately on new Chunk 0.
        let mut next_turn_gain: Option<f32> = None;
        let mut fresh_c0 = quiet_raw.clone();
        normalize_local_tts_pcm16_smoothed_in_place(&mut fresh_c0, 3.0, Some(&mut next_turn_gain));
        assert!((next_turn_gain.unwrap() - quiet_target).abs() < 1e-4);
        let fresh_rms = active_speech_rms(&fresh_c0).unwrap();
        let c1_rms = active_speech_rms(&c1).unwrap();
        assert!(fresh_rms > c1_rms * 1.5);
    }
}
