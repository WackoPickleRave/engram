use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use opus::{Application, Channels, Decoder, Encoder};
use serde_json::Value;
use str0m::channel::ChannelId;
use str0m::change::SdpAnswer;
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, Mutex, Notify};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::codex::rpc_client::{CodexRpcClient, RealtimeNotification, RealtimeStartParams};
use crate::state::ThinkingStepKind;

pub const WEBRTC_SAMPLE_RATE: u32 = 48_000;
pub const REALTIME_STREAM_SAMPLE_RATE: u32 = 24_000;
pub const OPUS_FRAME_SAMPLES_48K: usize = 960; // 20 ms @ 48 kHz
pub const NON_SILENCE_PEAK_THRESHOLD: u16 = 50;
pub const DEFAULT_NOISE_GATE_PEAK: u16 = 55;
pub const MAX_CONNECT_AUDIO_BUFFER_SAMPLES_48K: usize = 144_000; // 3.0 s @ 48 kHz
pub const CONNECT_LEADING_SILENCE_PREROLL_SAMPLES_48K: usize = 12_000; // 250 ms @ 48 kHz
pub const DEFAULT_WEBRTC_CONNECT_TIMEOUT: Duration = Duration::from_secs(7);

const BACKLOG_CATCHUP_THRESHOLD_FRAMES: usize = 3;
const OPUS_FRAME_INTERVAL_MS: u64 = 20;
const OPUS_BACKLOG_CATCHUP_INTERVAL_MS: u64 = 5;
const AGC_HOLD_SAMPLES_16K: usize = 7_200; // 450 ms @ 16 kHz
const MAX_SEEN_DELEGATION_IDS: usize = 64;

/// Pace outgoing Opus frames at 4x (5 ms) while `pending_48k` holds more than
/// 3 frames of backlog so cold-start buffering drains rapidly without sticky FIFO lag,
/// returning to normal 1x (20 ms) pacing once caught up.
pub(crate) fn next_opus_frame_interval_ms(pending_samples_48k: usize) -> u64 {
    if pending_samples_48k > BACKLOG_CATCHUP_THRESHOLD_FRAMES * OPUS_FRAME_SAMPLES_48K {
        OPUS_BACKLOG_CATCHUP_INTERVAL_MS
    } else {
        OPUS_FRAME_INTERVAL_MS
    }
}

/// Events emitted by an active WebRTC v3 realtime session.
#[derive(Debug, Clone)]
pub enum RealtimeEvent {
    Connected,
    UserTranscriptDelta(String),
    UserTranscriptDone(String),
    AssistantTranscriptDelta(String),
    AssistantTranscriptDone(String),
    AssistantAudioChunk { pcm16_48k: Vec<u8>, peak: u16 },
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
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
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

/// Linearly upsample 16 kHz mono PCM16 to 48 kHz mono (3x).
pub fn upsample_16k_to_48k(input: &[i16]) -> Vec<i16> {
    let mut out = Vec::with_capacity(input.len() * 3);
    for i in 0..input.len() {
        let a = input[i] as i32;
        let b = if i + 1 < input.len() {
            input[i + 1] as i32
        } else {
            a
        };
        out.push(a as i16);
        out.push(((a * 2 + b) / 3) as i16);
        out.push(((a + b * 2) / 3) as i16);
    }
    out
}

/// Downsample 48 kHz mono PCM16 to 24 kHz mono (2:1 sample-pair averaging).
pub fn downsample_48k_to_24k_i16(samples_48k: &[i16]) -> Vec<i16> {
    let mut out = Vec::with_capacity(samples_48k.len() / 2);
    for pair in samples_48k.chunks_exact(2) {
        let avg = ((pair[0] as i32 + pair[1] as i32) / 2) as i16;
        out.push(avg);
    }
    out
}

/// Downsample little-endian 48 kHz mono PCM16 bytes to 24 kHz mono PCM16 bytes.
pub fn downsample_48k_to_24k_pcm16_bytes(pcm16_48k: &[u8]) -> Vec<u8> {
    let samples = pcm16_le_bytes_to_i16(pcm16_48k);
    let downsampled = downsample_48k_to_24k_i16(&samples);
    i16_to_pcm16_le_bytes(&downsampled)
}

/// Buffers 16 kHz PCM16 input and produces 20 ms (960-sample @ 48 kHz) Opus frames.
pub struct OpusFrameEncoder {
    encoder: Encoder,
    pending_48k: VecDeque<i16>,
    opus_scratch: Vec<u8>,
    last_sample_16k: Option<i16>,
    input_gain: f32,
    agc_max_gain: f32,
    current_gain: f32,
    noise_gate_peak: u16,
    agc_hold_samples_16k: usize,
    pending_first_speech_48k: Option<usize>,
    bypass_agc: bool,
}

impl OpusFrameEncoder {
    pub fn new() -> Result<Self> {
        Self::with_gain(1.0)
    }

    pub fn with_gain(input_gain: f32) -> Result<Self> {
        Self::with_agc(input_gain, 1.0)
    }

    pub fn with_agc(base_gain: f32, agc_max_gain: f32) -> Result<Self> {
        Self::with_agc_and_noise_gate(base_gain, agc_max_gain, DEFAULT_NOISE_GATE_PEAK)
    }

    pub fn with_agc_and_noise_gate(
        base_gain: f32,
        agc_max_gain: f32,
        noise_gate_peak: u16,
    ) -> Result<Self> {
        let encoder = Encoder::new(WEBRTC_SAMPLE_RATE, Channels::Mono, Application::Voip)?;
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
        Ok(Self {
            encoder,
            pending_48k: VecDeque::with_capacity(OPUS_FRAME_SAMPLES_48K * 4),
            opus_scratch: vec![0u8; 4000],
            last_sample_16k: None,
            input_gain: sanitized_base,
            agc_max_gain: sanitized_agc_max,
            current_gain: sanitized_base,
            noise_gate_peak: sanitized_noise_gate,
            agc_hold_samples_16k: 0,
            pending_first_speech_48k: None,
            bypass_agc: false,
        })
    }

    /// Enable or disable Station-2 AGC bypass (used for browser/Web Live Voice mics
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
        self.pending_48k.len()
    }

    /// Keep at most `max_samples_48k` newest samples in `pending_48k`, dropping older ones.
    /// Returns the number of dropped samples.
    pub fn trim_pending_to_max_samples(&mut self, max_samples_48k: usize) -> usize {
        if self.pending_48k.len() <= max_samples_48k {
            return 0;
        }
        let drop_count = self.pending_48k.len() - max_samples_48k;
        self.pending_48k.drain(..drop_count);
        if let Some(idx) = self.pending_first_speech_48k {
            self.pending_first_speech_48k = Some(idx.saturating_sub(drop_count));
        }
        drop_count
    }

    /// Trim leading silence below `noise_gate_peak` from `pending_48k`,
    /// preserving up to `pre_roll_samples_48k` before the first speech frame (or keeping
    /// the newest `pre_roll_samples_48k` tail if the entire buffer is below gate).
    /// Returns the number of dropped samples.
    pub fn trim_leading_silence(&mut self, pre_roll_samples_48k: usize) -> usize {
        if self.pending_48k.len() <= pre_roll_samples_48k {
            return 0;
        }
        let drop_count = match self.pending_first_speech_48k {
            Some(idx) => idx.saturating_sub(pre_roll_samples_48k),
            None => self.pending_48k.len().saturating_sub(pre_roll_samples_48k),
        };
        if drop_count > 0 {
            self.pending_48k.drain(..drop_count);
            if let Some(idx) = self.pending_first_speech_48k {
                self.pending_first_speech_48k = Some(idx.saturating_sub(drop_count));
            }
        }
        drop_count
    }

    pub fn clear_pending(&mut self) {
        self.pending_48k.clear();
        self.last_sample_16k = None;
        self.pending_first_speech_48k = None;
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

        if frame_peak >= noise_gate_peak && self.pending_first_speech_48k.is_none() {
            self.pending_first_speech_48k = Some(self.pending_48k.len());
        }

        let effective_gain = if self.bypass_agc {
            1.0
        } else if self.agc_max_gain > 1.0 + f32::EPSILON {
            let max_gain = self.agc_max_gain.max(self.input_gain);
            let base_gain = self.input_gain.clamp(0.5, max_gain);
            let applied_gain = if frame_peak >= noise_gate_peak {
                self.agc_hold_samples_16k = AGC_HOLD_SAMPLES_16K;
                let desired = (TARGET_PEAK / frame_peak as f32).clamp(MIN_GAIN, max_gain);
                // Fast attack down to prevent clipping on loud peaks; fast attack up so quiet
                // first syllables (e.g. Station 2 VQE raw_peak ~110) reach usable level immediately.
                let alpha = if desired < self.current_gain { 0.65 } else { 0.70 };
                self.current_gain += alpha * (desired - self.current_gain);
                self.current_gain
            } else if self.agc_hold_samples_16k > 0 {
                self.agc_hold_samples_16k =
                    self.agc_hold_samples_16k.saturating_sub(samples_16k.len());
                // Hold AGC gain across quiet consonants/inter-syllable dips without boosting
                // pure room background noise between words.
                if frame_peak >= hold_consonant_floor {
                    self.current_gain
                } else {
                    base_gain
                }
            } else {
                // Slow release back to base input_gain only after the hold window expires.
                self.current_gain += 0.06 * (base_gain - self.current_gain);
                base_gain
            };
            if frame_peak > 0 {
                applied_gain
                    .min(26_000.0 / frame_peak as f32)
                    .max(0.5)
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
            if let Some(prev) = self.last_sample_16k {
                let a = prev as i32;
                let b = curr as i32;
                self.pending_48k.push_back(a as i16);
                self.pending_48k.push_back(((a * 2 + b) / 3) as i16);
                self.pending_48k.push_back(((a + b * 2) / 3) as i16);
            }
            self.last_sample_16k = Some(curr);
        }
    }

    pub fn pop_opus_frame(&mut self) -> Result<Option<Vec<u8>>> {
        if self.pending_48k.len() < OPUS_FRAME_SAMPLES_48K {
            return Ok(None);
        }
        let mut frame = [0i16; OPUS_FRAME_SAMPLES_48K];
        for slot in &mut frame {
            *slot = self.pending_48k.pop_front().unwrap_or(0);
        }
        if let Some(idx) = self.pending_first_speech_48k {
            self.pending_first_speech_48k = if self.pending_48k.is_empty() {
                None
            } else {
                Some(idx.saturating_sub(OPUS_FRAME_SAMPLES_48K))
            };
        }
        let len = self.encoder.encode(&frame, &mut self.opus_scratch)?;
        Ok(Some(self.opus_scratch[..len].to_vec()))
    }

    pub fn encode_silence_frame(&mut self) -> Result<Vec<u8>> {
        let silence = [0i16; OPUS_FRAME_SAMPLES_48K];
        let len = self.encoder.encode(&silence, &mut self.opus_scratch)?;
        Ok(self.opus_scratch[..len].to_vec())
    }
}

/// Apply soft-limited output gain to a PCM16 sample: linear up to 0.85 full-scale,
/// then smooth `tanh` compression towards ±32767 without harsh clipping.
pub fn apply_soft_gain(sample: i16, gain: f32) -> i16 {
    let x = (sample as f32 / 32768.0) * gain;
    let abs_x = x.abs();
    let y = if abs_x <= 0.85 {
        x
    } else {
        let excess = abs_x - 0.85;
        let compressed = 0.85 + 0.15 * (excess / 0.15).tanh();
        x.signum() * compressed
    };
    (y * 32767.0).round().clamp(-32768.0, 32767.0) as i16
}

/// Decodes incoming 48 kHz mono Opus RTP payloads into PCM16 LE bytes.
pub struct OpusFrameDecoder {
    decoder: Decoder,
    pcm_scratch: Vec<i16>,
    output_gain: f32,
}

impl OpusFrameDecoder {
    pub fn new() -> Result<Self> {
        Self::with_gain(1.0)
    }

    pub fn with_gain(output_gain: f32) -> Result<Self> {
        let decoder = Decoder::new(WEBRTC_SAMPLE_RATE, Channels::Mono)?;
        Ok(Self {
            decoder,
            pcm_scratch: vec![0i16; 5760],
            output_gain: output_gain.clamp(0.5, 10.0),
        })
    }

    pub fn decode_to_pcm16_bytes(&mut self, opus_payload: &[u8]) -> Result<(Vec<u8>, u16)> {
        let n = self
            .decoder
            .decode(opus_payload, &mut self.pcm_scratch, false)?;
        let slice = &mut self.pcm_scratch[..n];
        // Compute peak on raw (pre-gain) samples so comfort noise doesn't falsely open a stream.
        let raw_peak = slice.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        if (self.output_gain - 1.0).abs() > f32::EPSILON {
            let gain = self.output_gain;
            for sample in slice.iter_mut() {
                *sample = apply_soft_gain(*sample, gain);
            }
        }
        Ok((i16_to_pcm16_le_bytes(slice), raw_peak))
    }
}

fn discover_local_ipv4() -> Result<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0")?;
    s.connect("8.8.8.8:80")?;
    Ok(s.local_addr()?.ip())
}

fn extract_sdp_candidates(sdp: &str) -> Vec<&str> {
    sdp.lines()
        .map(str::trim)
        .filter(|line| line.starts_with("a=candidate:"))
        .collect()
}

/// `a=mid:` values of an SDP (one per m-section), in order.
pub(crate) fn extract_sdp_mids(sdp: &str) -> Vec<String> {
    sdp.lines()
        .filter_map(|line| line.trim().strip_prefix("a=mid:"))
        .map(|mid| mid.trim().to_string())
        .collect()
}

/// An SDP answer belongs to our offer only if every mid it answers was offered.
/// Answers without mids are accepted and left to str0m to validate.
pub(crate) fn sdp_answer_matches_offer_mids(answer_sdp: &str, offer_mids: &[String]) -> bool {
    extract_sdp_mids(answer_sdp)
        .iter()
        .all(|mid| offer_mids.iter().any(|m| m == mid))
}

/// `thread/realtime/closed` with reason `requested` is Codex acknowledging our own
/// `thread/realtime/stop`, i.e. it always refers to a previous session.
pub(crate) fn is_stale_requested_close(reason: Option<&str>) -> bool {
    reason.is_some_and(|r| r.eq_ignore_ascii_case("requested"))
}

struct SendErrorRateLimiter {
    window: Duration,
    last_logged_at: Option<Instant>,
    suppressed: u64,
}

impl SendErrorRateLimiter {
    fn new(window: Duration) -> Self {
        Self {
            window,
            last_logged_at: None,
            suppressed: 0,
        }
    }

    /// Returns `Some(suppressed_count)` when the caller should log the error now,
    /// or `None` when suppressed within the active rate-limit window.
    fn record_error(&mut self, now: Instant) -> Option<u64> {
        match self.last_logged_at {
            Some(prev) if now.duration_since(prev) < self.window => {
                self.suppressed += 1;
                None
            }
            _ => {
                let count = self.suppressed;
                self.suppressed = 0;
                self.last_logged_at = Some(now);
                Some(count)
            }
        }
    }
}

enum AudioLoopMsg {
    Pcm16(Vec<u8>),
    ClearPending,
    SetBypassAgc(bool),
}

/// Headless WebRTC v3 session for `codex app-server` realtime voice.
pub struct RealtimeWebRtcSession {
    thread_id: String,
    codex: Arc<CodexRpcClient>,
    audio_tx: mpsc::UnboundedSender<AudioLoopMsg>,
    // Kept alive so `oai_cmd_rx` stays open in `run_webrtc_loop` for the session's lifetime
    // (`response.cancel` is intentionally not sent on Codex Realtime v3).
    #[allow(dead_code)]
    oai_cmd_tx: mpsc::UnboundedSender<String>,
    event_rx: Mutex<Option<mpsc::UnboundedReceiver<RealtimeEvent>>>,
    stop_notify: Arc<Notify>,
    alive: Arc<AtomicBool>,
    loop_task: Mutex<Option<JoinHandle<()>>>,
}

impl RealtimeWebRtcSession {
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        codex: Arc<CodexRpcClient>,
        thread_id: String,
        prompt: Option<String>,
        input_gain: f32,
        agc_max_gain: f32,
        noise_gate_peak: u16,
        output_gain: f32,
    ) -> Result<Self> {
        Self::start_with_connect_timeout(
            codex,
            thread_id,
            prompt,
            input_gain,
            agc_max_gain,
            noise_gate_peak,
            output_gain,
            DEFAULT_WEBRTC_CONNECT_TIMEOUT,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn start_with_connect_timeout(
        codex: Arc<CodexRpcClient>,
        thread_id: String,
        prompt: Option<String>,
        input_gain: f32,
        agc_max_gain: f32,
        noise_gate_peak: u16,
        output_gain: f32,
        connect_timeout: Duration,
    ) -> Result<Self> {
        let socket =
            UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)).await?;
        let local_ip = discover_local_ipv4()?;
        let local_addr = SocketAddr::new(local_ip, socket.local_addr()?.port());

        let mut rtc = Rtc::new(Instant::now());
        rtc.add_local_candidate(Candidate::host(local_addr, Protocol::Udp)?);
        info!(thread_id = %thread_id, local_addr = %local_addr, "Added local WebRTC host ICE candidate");

        let mut change = rtc.sdp_api();
        let mid = change.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
        let dc_id = change.add_channel("oai-events".to_string());
        let (offer, pending_sdp) = change
            .apply()
            .ok_or_else(|| anyhow!("Failed to create WebRTC SDP offer"))?;
        let offer_sdp = offer.to_sdp_string();
        let offer_mids = extract_sdp_mids(&offer_sdp);
        let local_cands = extract_sdp_candidates(&offer_sdp);
        let local_candidates = local_cands.len();
        info!(
            thread_id = %thread_id,
            local_candidates,
            candidates = ?local_cands,
            "Offered local WebRTC ICE candidates"
        );

        let mut notif_rx = codex.subscribe_realtime();

        codex
            .realtime_start(RealtimeStartParams {
                thread_id: thread_id.clone(),
                sdp: offer_sdp,
                prompt,
            })
            .await?;

        // Wait for remote SDP answer or early error
        let answer_sdp = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match notif_rx.recv().await {
                    Ok(RealtimeNotification::Sdp {
                        thread_id: tid,
                        sdp,
                    }) if tid == thread_id => {
                        // A previous (aborted / misattributed) start on the same thread can
                        // still deliver its SDP answer after we subscribed; it answers a
                        // different offer and would fail with "Mid in answer is not in offer".
                        if !sdp_answer_matches_offer_mids(&sdp, &offer_mids) {
                            warn!(
                                thread_id = %thread_id,
                                answer_mids = ?extract_sdp_mids(&sdp),
                                offer_mids = ?offer_mids,
                                "Ignoring stale realtime SDP answer for a previous offer"
                            );
                            continue;
                        }
                        return Ok(sdp);
                    }
                    Ok(RealtimeNotification::Error {
                        thread_id: tid,
                        message,
                    }) if tid == thread_id => return Err(anyhow!("Realtime error: {message}")),
                    Ok(RealtimeNotification::Closed {
                        thread_id: tid,
                        reason,
                    }) if tid == thread_id => {
                        // `requested` is the echo of our own `thread/realtime/stop` for the
                        // previous session on this thread (it lands after we subscribed).
                        // Nobody stops a session that is still being started, so it never
                        // refers to this start; treating it as fatal made the next start
                        // race the one Codex had actually accepted.
                        if is_stale_requested_close(reason.as_deref()) {
                            info!(
                                thread_id = %thread_id,
                                "Ignoring stale realtime closed(requested) from previous session while waiting for SDP"
                            );
                            continue;
                        }
                        return Err(anyhow!("Realtime closed before SDP: {reason:?}"));
                    }
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        return Err(anyhow!("Codex realtime notification channel closed"));
                    }
                }
            }
        })
        .await
        .map_err(|_| anyhow!("Timed out waiting for thread/realtime/sdp"))??;

        let remote_cands = extract_sdp_candidates(&answer_sdp);
        let remote_candidates = remote_cands.len();
        info!(
            thread_id = %thread_id,
            remote_candidates,
            candidates = ?remote_cands,
            "Received remote WebRTC ICE candidates in SDP answer"
        );

        let answer = SdpAnswer::from_sdp_string(&answer_sdp)?;
        rtc.sdp_api().accept_answer(pending_sdp, answer)?;

        let (audio_tx, audio_rx) = mpsc::unbounded_channel();
        let (oai_cmd_tx, oai_cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let stop_notify = Arc::new(Notify::new());
        let alive = Arc::new(AtomicBool::new(true));

        let loop_task = tokio::spawn(run_webrtc_loop(
            thread_id.clone(),
            rtc,
            socket,
            local_addr,
            mid,
            dc_id,
            notif_rx,
            audio_rx,
            oai_cmd_rx,
            event_tx,
            Arc::clone(&stop_notify),
            Arc::clone(&alive),
            input_gain,
            agc_max_gain,
            noise_gate_peak,
            output_gain,
            connect_timeout,
            local_candidates,
            remote_candidates,
        ));

        Ok(Self {
            thread_id,
            codex,
            audio_tx,
            oai_cmd_tx,
            event_rx: Mutex::new(Some(event_rx)),
            stop_notify,
            alive,
            loop_task: Mutex::new(Some(loop_task)),
        })
    }

    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub fn send_pcm16_16k(&self, pcm16: Vec<u8>) -> Result<()> {
        if !self.is_alive() {
            return Err(anyhow!("Realtime WebRTC session is closed"));
        }
        self.audio_tx
            .send(AudioLoopMsg::Pcm16(pcm16))
            .map_err(|_| anyhow!("Realtime WebRTC audio channel closed"))
    }

    /// Drop any locally queued unsent PCM samples in the Opus encoder buffer without
    /// closing the WebRTC session or sending unsupported `oai-events` commands.
    pub fn clear_pending_audio(&self) {
        if self.is_alive() {
            let _ = self.audio_tx.send(AudioLoopMsg::ClearPending);
        }
    }

    /// Toggle Station-2 AGC bypass on the Opus encoder (true for browser/Web Live Voice mics).
    pub fn set_bypass_agc(&self, bypass: bool) {
        if self.is_alive() {
            let _ = self.audio_tx.send(AudioLoopMsg::SetBypassAgc(bypass));
        }
    }

    /// Codex Realtime v3 rejects `response.cancel` with `Invalid value: 'response.cancel'`
    /// and tears down the WebRTC session, so local audio suppression (`realtime_ignore_audio_until`)
    /// and playback abort are used instead of sending a DataChannel cancel command.
    pub fn send_response_cancel(&self) -> Result<()> {
        if !self.is_alive() {
            return Err(anyhow!("Realtime WebRTC session is closed"));
        }
        debug!(
            thread_id = %self.thread_id,
            "Skipping unsupported response.cancel on Codex Realtime v3"
        );
        Ok(())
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
        if let Err(err) = self.codex.realtime_stop(&self.thread_id).await {
            debug!("thread/realtime/stop returned: {err}");
        }
        info!("RealtimeWebRtcSession shut down for thread {}", self.thread_id);
    }

    /// Create an in-memory stub `RealtimeWebRtcSession` backed by a real `OpusFrameEncoder`
    /// loop for testing `clear_pending_audio()` and `pending_48k` hygiene on turn boundaries.
    #[doc(hidden)]
    pub fn new_stub_for_test(
        codex: Arc<CodexRpcClient>,
    ) -> (
        Self,
        mpsc::UnboundedSender<RealtimeEvent>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let (audio_tx, mut audio_rx) = mpsc::unbounded_channel();
        let (oai_cmd_tx, _oai_cmd_rx) = mpsc::unbounded_channel();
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
            let mut enc = OpusFrameEncoder::with_agc_and_noise_gate(3.0, 24.0, DEFAULT_NOISE_GATE_PEAK)
                .expect("stub OpusFrameEncoder");
            loop {
                tokio::select! {
                    _ = stop_bg.notified() => {
                        while let Ok(msg) = audio_rx.try_recv() {
                            if matches!(msg, AudioLoopMsg::ClearPending) {
                                enc.clear_pending();
                                pending_bg.store(0, Ordering::SeqCst);
                                clear_bg.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                        break;
                    }
                    msg = audio_rx.recv() => match msg {
                        Some(AudioLoopMsg::Pcm16(pcm)) => {
                            enc.push_pcm16_16k(&pcm);
                            pending_bg.store(enc.pending_samples_len(), Ordering::SeqCst);
                        }
                        Some(AudioLoopMsg::ClearPending) => {
                            enc.clear_pending();
                            pending_bg.store(0, Ordering::SeqCst);
                            clear_bg.fetch_add(1, Ordering::SeqCst);
                        }
                        Some(AudioLoopMsg::SetBypassAgc(bypass)) => {
                            enc.set_bypass_agc(bypass);
                        }
                        None => break,
                    }
                }
            }
            alive_bg.store(false, Ordering::SeqCst);
        });

        let session = Self {
            thread_id: "thr-stub-test".to_string(),
            codex,
            audio_tx,
            oai_cmd_tx,
            event_rx: Mutex::new(Some(event_rx)),
            stop_notify,
            alive,
            loop_task: Mutex::new(Some(loop_task)),
        };
        (session, event_tx, pending_samples, clear_calls)
    }
}

struct ParsedRealtimeStep {
    step_id: String,
    kind: ThinkingStepKind,
    label: String,
    detail: Option<String>,
    is_delegation: bool,
    reasoning_text: Option<String>,
    is_failed: bool,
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

fn extract_arg_value_preview(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
            if let Some(inner) = extract_arg_value_preview(&parsed) {
                return Some(inner);
            }
        }
        return Some(truncate_preview(trimmed, 80));
    }
    if let Some(obj) = val.as_object() {
        for key in ["query", "q", "goal", "task", "prompt", "url", "command", "cmd", "path", "text"] {
            if let Some(s) = obj.get(key).and_then(|v| v.as_str()).map(str::trim) {
                if !s.is_empty() {
                    return Some(truncate_preview(s, 80));
                }
            }
        }
        if let Ok(serialized) = serde_json::to_string(obj) {
            if serialized != "{}" {
                return Some(truncate_preview(&serialized, 80));
            }
        }
    }
    None
}

fn extract_reasoning_text(item: &Value) -> Option<String> {
    if let Some(s) = item.get("text").and_then(|v| v.as_str()).map(str::trim) {
        if !s.is_empty() {
            return Some(s.to_string());
        }
    }
    for key in ["summary", "content"] {
        if let Some(val) = item.get(key) {
            if let Some(s) = val.as_str().map(str::trim) {
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
            if let Some(arr) = val.as_array() {
                let joined: Vec<&str> = arr
                    .iter()
                    .filter_map(|v| {
                        v.as_str()
                            .or_else(|| v.get("text").and_then(|t| t.as_str()))
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                    .collect();
                if !joined.is_empty() {
                    return Some(joined.join("\n"));
                }
            }
        }
    }
    None
}

fn parse_realtime_item(item: &Value) -> Option<ParsedRealtimeStep> {
    let item_type = item.get("type").and_then(|v| v.as_str())?;
    let lower = item_type.to_ascii_lowercase();
    let step_id = item
        .get("id")
        .or_else(|| item.get("call_id"))
        .or_else(|| item.get("item_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("rt-{lower}"));

    let status_str = item
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_failed = matches!(status_str.as_str(), "failed" | "error" | "cancelled")
        || item.get("error").is_some_and(|v| !v.is_null());

    if lower.contains("handoff")
        || lower.contains("delegation")
        || lower.contains("turninputaccepted")
        || lower.contains("turn_input_accepted")
    {
        let detail = item
            .get("goal")
            .or_else(|| item.get("arguments"))
            .or_else(|| item.get("input"))
            .or_else(|| item.get("text"))
            .and_then(extract_arg_value_preview)
            .or_else(|| {
                item.get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| truncate_preview(s, 80))
            });
        return Some(ParsedRealtimeStep {
            step_id,
            kind: ThinkingStepKind::Tool,
            label: "Передача в Codex".to_string(),
            detail,
            is_delegation: true,
            reasoning_text: None,
            is_failed,
        });
    }

    if lower.contains("web_search") || lower == "websearch" {
        let action_type = item
            .pointer("/action/type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let query_or_url = item
            .get("query")
            .and_then(|v| v.as_str())
            .or_else(|| item.pointer("/action/query").and_then(|v| v.as_str()))
            .or_else(|| item.pointer("/action/url").and_then(|v| v.as_str()))
            .or_else(|| item.get("url").and_then(|v| v.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_preview(s, 80))
            .or_else(|| item.get("arguments").and_then(extract_arg_value_preview));

        let (label, detail) = if action_type.contains("open") && item.pointer("/action/query").is_none() {
            ("Открывает сайт".to_string(), query_or_url)
        } else {
            (
                "Поиск в сети".to_string(),
                query_or_url.map(|q| format!("«{q}»")),
            )
        };
        return Some(ParsedRealtimeStep {
            step_id,
            kind: ThinkingStepKind::Tool,
            label,
            detail,
            is_delegation: false,
            reasoning_text: None,
            is_failed,
        });
    }

    if lower.contains("mcp") {
        let tool_name = item
            .get("name")
            .or_else(|| item.get("tool"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let label = match tool_name {
            Some(n) => format!("MCP: {n}"),
            None => "MCP инструмент".to_string(),
        };
        let detail = item
            .get("arguments")
            .or_else(|| item.get("input"))
            .and_then(extract_arg_value_preview);
        return Some(ParsedRealtimeStep {
            step_id,
            kind: ThinkingStepKind::Tool,
            label,
            detail,
            is_delegation: false,
            reasoning_text: None,
            is_failed,
        });
    }

    if lower.contains("function_call") || lower.contains("tool_call") || lower == "tool" {
        let tool_name = item
            .get("name")
            .or_else(|| item.get("tool"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let detail = item
            .get("arguments")
            .or_else(|| item.get("input"))
            .and_then(extract_arg_value_preview);
        let is_delegation = tool_name
            .map(|n| {
                let nl = n.to_ascii_lowercase();
                nl.contains("handoff") || nl == "codex" || nl.contains("delegate")
            })
            .unwrap_or(false);
        let label = if is_delegation {
            "Передача в Codex".to_string()
        } else {
            match tool_name {
                Some(n) => format!("Инструмент: {n}"),
                None => "Инструмент".to_string(),
            }
        };
        return Some(ParsedRealtimeStep {
            step_id,
            kind: ThinkingStepKind::Tool,
            label,
            detail,
            is_delegation,
            reasoning_text: None,
            is_failed,
        });
    }

    if lower.contains("reasoning") {
        let reasoning_text = extract_reasoning_text(item);
        let detail = reasoning_text.as_deref().map(|s| truncate_preview(s, 80));
        return Some(ParsedRealtimeStep {
            step_id,
            kind: ThinkingStepKind::Reasoning,
            label: "Обдумывание".to_string(),
            detail,
            is_delegation: false,
            reasoning_text,
            is_failed,
        });
    }

    None
}

fn forward_codex_notification(
    notif: RealtimeNotification,
    thread_id: &str,
    event_tx: &mpsc::UnboundedSender<RealtimeEvent>,
    alive: &AtomicBool,
    seen_delegations: &mut VecDeque<String>,
) -> bool {
    if notif.thread_id() != thread_id {
        return false;
    }
    match notif {
        RealtimeNotification::TranscriptDelta { role, delta, .. } => {
            if role == "user" {
                let _ = event_tx.send(RealtimeEvent::UserTranscriptDelta(delta));
            } else if role == "assistant" {
                let _ = event_tx.send(RealtimeEvent::AssistantTranscriptDelta(delta));
            }
        }
        RealtimeNotification::TranscriptDone { role, text, .. } => {
            if role == "user" {
                let _ = event_tx.send(RealtimeEvent::UserTranscriptDone(text));
            } else if role == "assistant" {
                let _ = event_tx.send(RealtimeEvent::AssistantTranscriptDone(text));
            }
        }
        RealtimeNotification::ItemTranscriptDelta { item_id, delta, .. } => {
            if !delta.is_empty()
                && (item_id.starts_with("rs_") || item_id.to_ascii_lowercase().contains("reasoning"))
            {
                let _ = event_tx.send(RealtimeEvent::ReasoningDelta(delta));
            }
        }
        RealtimeNotification::ItemStarted { item, .. }
        | RealtimeNotification::ItemAdded { item, .. } => {
            if let Some(parsed) = parse_realtime_item(&item) {
                if parsed.is_delegation
                    && !seen_delegations.iter().any(|id| id == &parsed.step_id)
                {
                    if seen_delegations.len() >= MAX_SEEN_DELEGATION_IDS {
                        seen_delegations.pop_front();
                    }
                    seen_delegations.push_back(parsed.step_id.clone());
                    let _ = event_tx.send(RealtimeEvent::DelegationStarted {
                        step_id: parsed.step_id.clone(),
                    });
                }
                if let Some(rtxt) = parsed.reasoning_text {
                    let _ = event_tx.send(RealtimeEvent::ReasoningDelta(rtxt));
                }
                let _ = event_tx.send(RealtimeEvent::StepStarted {
                    step_id: parsed.step_id,
                    kind: parsed.kind,
                    label: parsed.label,
                    detail: parsed.detail,
                });
            }
        }
        RealtimeNotification::ItemCompleted { item, .. } => {
            if let Some(parsed) = parse_realtime_item(&item) {
                if parsed.is_delegation {
                    seen_delegations.retain(|id| id != &parsed.step_id);
                    if parsed.is_failed {
                        let _ = event_tx.send(RealtimeEvent::DelegationFailed {
                            step_id: parsed.step_id.clone(),
                        });
                    }
                }
                if let Some(rtxt) = parsed.reasoning_text {
                    let _ = event_tx.send(RealtimeEvent::ReasoningDelta(rtxt));
                }
                let _ = event_tx.send(RealtimeEvent::StepCompleted {
                    step_id: parsed.step_id,
                    kind: parsed.kind,
                    label: parsed.label,
                    detail: parsed.detail,
                    is_failed: parsed.is_failed,
                });
            }
        }
        RealtimeNotification::Error { message, .. } => {
            let _ = event_tx.send(RealtimeEvent::Error(message));
        }
        RealtimeNotification::Closed { reason, .. } => {
            seen_delegations.clear();
            let _ = event_tx.send(RealtimeEvent::Closed(reason));
            alive.store(false, Ordering::SeqCst);
            return true;
        }
        RealtimeNotification::Started { .. } | RealtimeNotification::Sdp { .. } => {}
    }
    false
}

#[allow(clippy::too_many_arguments)]
async fn run_webrtc_loop(
    thread_id: String,
    mut rtc: Rtc,
    socket: UdpSocket,
    local_addr: SocketAddr,
    mid: str0m::media::Mid,
    dc_id: ChannelId,
    mut notif_rx: tokio::sync::broadcast::Receiver<RealtimeNotification>,
    mut audio_rx: mpsc::UnboundedReceiver<AudioLoopMsg>,
    mut oai_cmd_rx: mpsc::UnboundedReceiver<String>,
    event_tx: mpsc::UnboundedSender<RealtimeEvent>,
    stop_notify: Arc<Notify>,
    alive: Arc<AtomicBool>,
    input_gain: f32,
    agc_max_gain: f32,
    noise_gate_peak: u16,
    output_gain: f32,
    connect_timeout: Duration,
    local_candidates: usize,
    remote_candidates: usize,
) {
    let mut encoder = match OpusFrameEncoder::with_agc_and_noise_gate(
        input_gain,
        agc_max_gain,
        noise_gate_peak,
    ) {
        Ok(e) => {
            info!(
                thread_id = %thread_id,
                input_gain = e.input_gain(),
                agc_max_gain = e.agc_max_gain(),
                noise_gate_peak = e.noise_gate_peak(),
                "Initialized OpusFrameEncoder for Codex Realtime WebRTC"
            );
            e
        }
        Err(err) => {
            let _ = event_tx.send(RealtimeEvent::Error(format!("Opus encoder init failed: {err}")));
            alive.store(false, Ordering::SeqCst);
            return;
        }
    };
    let mut decoder = match OpusFrameDecoder::with_gain(output_gain) {
        Ok(d) => d,
        Err(err) => {
            let _ = event_tx.send(RealtimeEvent::Error(format!("Opus decoder init failed: {err}")));
            alive.store(false, Ordering::SeqCst);
            return;
        }
    };

    let connect_started_at = Instant::now();
    let connect_deadline = connect_started_at + connect_timeout;
    let mut last_ice_state = IceConnectionState::New;
    let mut send_err_limiter = SendErrorRateLimiter::new(Duration::from_secs(2));
    let mut connected = false;
    let mut dc_open = false;
    let mut opus_pt: Option<Pt> = None;
    let mut next_frame_at: Option<Instant> = None;
    let mut rtp_ts: u64 = 0;
    let mut udp_buf = vec![0u8; 4096];
    let mut seen_delegations = VecDeque::new();

    loop {
        if !alive.load(Ordering::SeqCst) {
            break;
        }

        // Drain incoming PCM16 audio into encoder buffer
        while let Ok(msg) = audio_rx.try_recv() {
            match msg {
                AudioLoopMsg::Pcm16(pcm) => encoder.push_pcm16_16k(&pcm),
                AudioLoopMsg::ClearPending => encoder.clear_pending(),
                AudioLoopMsg::SetBypassAgc(bypass) => encoder.set_bypass_agc(bypass),
            }
        }

        // Poll str0m outputs
        let timeout = loop {
            match rtc.poll_output() {
                Ok(Output::Timeout(v)) => break v,
                Ok(Output::Transmit(tx)) => {
                    if let Err(err) = socket.send_to(&tx.contents, tx.destination).await {
                        if let Some(suppressed) = send_err_limiter.record_error(Instant::now()) {
                            warn!(
                                thread_id = %thread_id,
                                destination = %tx.destination,
                                suppressed,
                                "WebRTC UDP send_to error: {err}"
                            );
                        }
                    }
                }
                Ok(Output::Event(ev)) => match ev {
                    Event::Connected => {
                        if !connected {
                            connected = true;
                            next_frame_at = Some(Instant::now());
                            while let Ok(msg) = audio_rx.try_recv() {
                                match msg {
                                    AudioLoopMsg::Pcm16(pcm) => encoder.push_pcm16_16k(&pcm),
                                    AudioLoopMsg::ClearPending => encoder.clear_pending(),
                                    AudioLoopMsg::SetBypassAgc(bypass) => {
                                        encoder.set_bypass_agc(bypass)
                                    }
                                }
                            }
                            let dropped_silence = encoder
                                .trim_leading_silence(CONNECT_LEADING_SILENCE_PREROLL_SAMPLES_48K);
                            let dropped = encoder
                                .trim_pending_to_max_samples(MAX_CONNECT_AUDIO_BUFFER_SAMPLES_48K);
                            let buffered_samples_48k = encoder.pending_samples_len();
                            info!(
                                thread_id = %thread_id,
                                elapsed_ms = connect_started_at.elapsed().as_millis(),
                                buffered_samples_48k,
                                dropped_silence_samples_48k = dropped_silence,
                                dropped_samples_48k = dropped,
                                ?last_ice_state,
                                "WebRTC ICE/DTLS connected"
                            );
                            if let Some(writer) = rtc.writer(mid) {
                                opus_pt = writer
                                    .payload_params()
                                    .find(|p| p.spec().codec == str0m::format::Codec::Opus)
                                    .map(|p| p.pt());
                                if opus_pt.is_none() {
                                    warn!("Opus codec was not negotiated in WebRTC answer");
                                    let _ = event_tx.send(RealtimeEvent::Error(
                                        "Opus codec not negotiated in WebRTC answer".to_string(),
                                    ));
                                }
                            }
                            let _ = event_tx.send(RealtimeEvent::Connected);
                        }
                    }
                    Event::ChannelOpen(id, label) => {
                        if id == dc_id {
                            dc_open = true;
                            debug!(thread_id = %thread_id, label = %label, "oai-events DataChannel opened");
                            while let Ok(cmd) = oai_cmd_rx.try_recv() {
                                if let Some(mut ch) = rtc.channel(dc_id) {
                                    if let Err(err) = ch.write(false, cmd.as_bytes()) {
                                        warn!(thread_id = %thread_id, "Failed to write oai-events command: {err}");
                                    }
                                }
                            }
                        }
                    }
                    Event::IceConnectionStateChange(state) => {
                        last_ice_state = state;
                        if state == IceConnectionState::Disconnected {
                            let elapsed_ms = connect_started_at.elapsed().as_millis();
                            warn!(
                                thread_id = %thread_id,
                                ?state,
                                elapsed_ms,
                                local_candidates,
                                remote_candidates,
                                "WebRTC ICE connection state changed to Disconnected"
                            );
                            let _ = event_tx.send(RealtimeEvent::Error(format!(
                                "WebRTC ICE disconnected after {elapsed_ms}ms (last_ice_state={state:?}, local_candidates={local_candidates}, remote_candidates={remote_candidates})"
                            )));
                            alive.store(false, Ordering::SeqCst);
                            return;
                        }
                        info!(
                            thread_id = %thread_id,
                            ?state,
                            "WebRTC ICE connection state changed"
                        );
                    }
                    Event::MediaData(data) => {
                        if !data.data.is_empty() {
                            if let Ok((pcm16_48k, peak)) = decoder.decode_to_pcm16_bytes(&data.data)
                            {
                                if !pcm16_48k.is_empty() {
                                    let _ = event_tx.send(RealtimeEvent::AssistantAudioChunk {
                                        pcm16_48k,
                                        peak,
                                    });
                                }
                            }
                        }
                    }
                    Event::ChannelData(d) => {
                        if let Ok(val) = serde_json::from_slice::<Value>(&d.data) {
                            if val.get("type").and_then(|v| v.as_str()) == Some("turn.done") {
                                if val.get("turn").and_then(|t| t.get("role")).and_then(|r| r.as_str())
                                    == Some("assistant")
                                {
                                    let text = val
                                        .get("turn")
                                        .and_then(|t| t.get("transcript"))
                                        .and_then(|t| t.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    let _ = event_tx.send(RealtimeEvent::AssistantTurnDone(text));
                                }
                            }
                        }
                    }
                    _ => {}
                },
                Err(err) => {
                    warn!("str0m poll_output error: {err}");
                    let _ = event_tx.send(RealtimeEvent::Error(format!("WebRTC error: {err}")));
                    alive.store(false, Ordering::SeqCst);
                    return;
                }
            }
        };

        // Drain Codex realtime notifications
        loop {
            match notif_rx.try_recv() {
                Ok(notif) => {
                    if forward_codex_notification(
                        notif,
                        &thread_id,
                        &event_tx,
                        &alive,
                        &mut seen_delegations,
                    ) {
                        return;
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }

        if !connected && Instant::now() >= connect_deadline {
            let elapsed_ms = connect_started_at.elapsed().as_millis();
            warn!(
                thread_id = %thread_id,
                elapsed_ms,
                ?last_ice_state,
                local_candidates,
                remote_candidates,
                "WebRTC ICE/DTLS connect timeout"
            );
            let _ = event_tx.send(RealtimeEvent::Error(format!(
                "WebRTC ICE/DTLS connect timeout after {elapsed_ms}ms (last_ice_state={last_ice_state:?}, local_candidates={local_candidates}, remote_candidates={remote_candidates})"
            )));
            alive.store(false, Ordering::SeqCst);
            return;
        }

        let mut next_wake = match next_frame_at {
            Some(nf) if nf < timeout => nf,
            _ => timeout,
        };
        if !connected && connect_deadline < next_wake {
            next_wake = connect_deadline;
        }
        let sleep_dur = next_wake.saturating_duration_since(Instant::now());

        tokio::select! {
            _ = stop_notify.notified() => {
                break;
            }
            Some(cmd) = oai_cmd_rx.recv(), if dc_open => {
                if let Some(mut ch) = rtc.channel(dc_id) {
                    if let Err(err) = ch.write(false, cmd.as_bytes()) {
                        warn!(thread_id = %thread_id, "Failed to write oai-events command: {err}");
                    }
                }
            }
            notif_res = notif_rx.recv() => {
                match notif_res {
                    Ok(notif) => {
                        if forward_codex_notification(
                            notif,
                            &thread_id,
                            &event_tx,
                            &alive,
                            &mut seen_delegations,
                        ) {
                            return;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        let _ = event_tx.send(RealtimeEvent::Closed(Some("codex_rpc_closed".to_string())));
                        alive.store(false, Ordering::SeqCst);
                        return;
                    }
                }
            }
            res = socket.recv_from(&mut udp_buf) => {
                if let Ok((n, source)) = res {
                    if let Ok(contents) = (&udp_buf[..n]).try_into() {
                        let input = Input::Receive(
                            Instant::now(),
                            Receive {
                                proto: Protocol::Udp,
                                source,
                                destination: local_addr,
                                contents,
                            },
                        );
                        if let Err(err) = rtc.handle_input(input) {
                            warn!("str0m handle_input error: {err}");
                        }
                    }
                }
            }
            _ = tokio::time::sleep(sleep_dur) => {
                let _ = rtc.handle_input(Input::Timeout(Instant::now()));
            }
        }

        if connected {
            if let Some(nf) = next_frame_at {
                let now = Instant::now();
                if now >= nf {
                    if let (Some(writer), Some(pt)) = (rtc.writer(mid), opus_pt) {
                        let frame_bytes = match encoder.pop_opus_frame() {
                            Ok(Some(b)) => Some(b),
                            Ok(None) => encoder.encode_silence_frame().ok(),
                            Err(_) => None,
                        };
                        if let Some(opus_bytes) = frame_bytes {
                            let _ = writer.write(
                                pt,
                                now,
                                MediaTime::new(rtp_ts, Frequency::FORTY_EIGHT_KHZ),
                                opus_bytes.as_slice(),
                            );
                            rtp_ts += OPUS_FRAME_SAMPLES_48K as u64;
                        }
                    }
                    let interval = Duration::from_millis(next_opus_frame_interval_ms(
                        encoder.pending_samples_len(),
                    ));
                    next_frame_at = Some(if nf + Duration::from_millis(100) < now {
                        now + interval
                    } else {
                        nf + interval
                    });
                }
            }
        }
    }

    alive.store(false, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pcm16_upsample_16k_to_48k_and_opus_roundtrip() {
        // Generate 641 samples of 440 Hz sine wave at 16 kHz, pushed in two chunks
        // (640 intervals * 3 = 1920 samples @ 48 kHz = 2 full 20 ms frames).
        let samples_16k: Vec<i16> = (0..641)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                ((2.0 * std::f32::consts::PI * 440.0 * t).sin() * 12_000.0) as i16
            })
            .collect();
        let bytes_chunk1 = i16_to_pcm16_le_bytes(&samples_16k[..320]);
        let bytes_chunk2 = i16_to_pcm16_le_bytes(&samples_16k[320..]);

        let mut enc = OpusFrameEncoder::new().expect("opus encoder");
        let mut dec = OpusFrameDecoder::new().expect("opus decoder");

        enc.push_pcm16_16k(&bytes_chunk1);
        enc.push_pcm16_16k(&bytes_chunk2);

        let mut encoded_frames = Vec::new();
        while let Some(frame) = enc.pop_opus_frame().expect("pop frame") {
            encoded_frames.push(frame);
        }
        assert_eq!(encoded_frames.len(), 2);

        let mut total_decoded_bytes = 0usize;
        let mut max_peak = 0u16;
        for frame in &encoded_frames {
            let (pcm_48k, peak) = dec.decode_to_pcm16_bytes(frame).expect("decode");
            assert_eq!(pcm_48k.len(), OPUS_FRAME_SAMPLES_48K * 2);
            total_decoded_bytes += pcm_48k.len();
            max_peak = max_peak.max(peak);
        }
        assert_eq!(total_decoded_bytes, 2 * OPUS_FRAME_SAMPLES_48K * 2);
        assert!(max_peak > NON_SILENCE_PEAK_THRESHOLD);
    }

    #[test]
    fn test_opus_encoder_chunk_boundary_continuity() {
        let mut enc_single = OpusFrameEncoder::new().expect("enc1");
        let mut enc_split = OpusFrameEncoder::new().expect("enc2");

        let ramp: Vec<i16> = (0..321).map(|i| (i * 50) as i16).collect();
        enc_single.push_pcm16_16k(&i16_to_pcm16_le_bytes(&ramp));

        enc_split.push_pcm16_16k(&i16_to_pcm16_le_bytes(&ramp[..160]));
        enc_split.push_pcm16_16k(&i16_to_pcm16_le_bytes(&ramp[160..]));

        assert_eq!(enc_single.pending_48k, enc_split.pending_48k);
        assert_eq!(enc_single.pop_opus_frame().unwrap(), enc_split.pop_opus_frame().unwrap());
    }

    #[test]
    fn test_apply_soft_gain_boosts_quiet_and_limits_loud() {
        // Quiet sample (~1000) with 2.5x gain stays linear -> ~2500
        let boosted = apply_soft_gain(1000, 2.5);
        assert!((boosted - 2500).abs() <= 2, "got {boosted}");

        // Loud sample (30000) with 2.5x gain is soft-limited without wrapping or exceeding i16::MAX
        let limited = apply_soft_gain(30_000, 2.5);
        assert!(limited > 27_852 && limited <= i16::MAX, "got {limited}");

        // Negative loud sample (-30000) with 2.5x gain is symmetrically soft-limited
        let limited_neg = apply_soft_gain(-30_000, 2.5);
        assert!(limited_neg < -27_852 && limited_neg >= -i16::MAX, "got {limited_neg}");
    }

    #[test]
    fn test_opus_decoder_gain_preserves_raw_peak() {
        // 1) Quiet 440 Hz sine (amplitude ~800): raw peak ~800, boosted PCM ~2.5x
        let quiet_samples: Vec<i16> = (0..641)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                ((2.0 * std::f32::consts::PI * 440.0 * t).sin() * 800.0) as i16
            })
            .collect();
        let mut enc = OpusFrameEncoder::new().expect("enc");
        enc.push_pcm16_16k(&i16_to_pcm16_le_bytes(&quiet_samples));
        let frame = enc.pop_opus_frame().expect("pop").expect("frame");

        let mut dec_unity = OpusFrameDecoder::with_gain(1.0).expect("dec_unity");
        let (pcm_unity_bytes, peak_unity) = dec_unity.decode_to_pcm16_bytes(&frame).expect("dec1");

        let mut dec_boost = OpusFrameDecoder::with_gain(2.5).expect("dec_boost");
        let (pcm_boost_bytes, peak_boost) = dec_boost.decode_to_pcm16_bytes(&frame).expect("dec2");

        // Raw pre-gain peak must be identical regardless of output_gain
        assert_eq!(peak_boost, peak_unity);

        let unity_peak = pcm16_le_bytes_to_i16(&pcm_unity_bytes)
            .into_iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        let boost_peak = pcm16_le_bytes_to_i16(&pcm_boost_bytes)
            .into_iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        let ratio = boost_peak as f32 / unity_peak.max(1) as f32;
        assert!(
            (ratio - 2.5).abs() < 0.15,
            "expected ~2.5x boost, got {ratio} ({unity_peak} -> {boost_peak})"
        );

        // 2) Very quiet comfort noise (amplitude 20 < NON_SILENCE_PEAK_THRESHOLD=50):
        // even with 6.0x gain, raw peak stays < NON_SILENCE_PEAK_THRESHOLD so stream won't falsely open.
        let noise_samples: Vec<i16> = (0..641)
            .map(|i| if i % 2 == 0 { 20 } else { -20 })
            .collect();
        let mut enc_noise = OpusFrameEncoder::new().expect("enc_noise");
        enc_noise.push_pcm16_16k(&i16_to_pcm16_le_bytes(&noise_samples));
        let noise_frame = enc_noise.pop_opus_frame().expect("pop").expect("frame");
        let mut dec_max = OpusFrameDecoder::with_gain(6.0).expect("dec_max");
        let (_noise_pcm, noise_raw_peak) = dec_max.decode_to_pcm16_bytes(&noise_frame).expect("dec3");
        assert!(
            noise_raw_peak < NON_SILENCE_PEAK_THRESHOLD,
            "raw peak {noise_raw_peak} should stay below threshold"
        );
    }

    #[test]
    fn test_send_error_rate_limiter() {
        let mut limiter = SendErrorRateLimiter::new(Duration::from_secs(2));
        let t0 = Instant::now();
        assert_eq!(limiter.record_error(t0), Some(0));
        assert_eq!(limiter.record_error(t0 + Duration::from_millis(200)), None);
        assert_eq!(limiter.record_error(t0 + Duration::from_millis(500)), None);
        assert_eq!(limiter.record_error(t0 + Duration::from_millis(1500)), None);
        assert_eq!(limiter.record_error(t0 + Duration::from_secs(2)), Some(3));
        assert_eq!(limiter.record_error(t0 + Duration::from_secs(2)), None);
    }

    #[tokio::test]
    async fn test_webrtc_connect_timeout_emits_error_and_exits() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.expect("bind udp");
        let local_addr = socket.local_addr().expect("local_addr");
        let mut rtc = Rtc::new(Instant::now());
        rtc.add_local_candidate(Candidate::host(local_addr, Protocol::Udp).expect("host cand"));
        let mut change = rtc.sdp_api();
        let mid = change.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
        let dc_id = change.add_channel("oai-events".to_string());
        let (_offer, _pending) = change.apply().expect("offer");

        let (_notif_tx, notif_rx) = tokio::sync::broadcast::channel(8);
        let (_audio_tx, audio_rx) = mpsc::unbounded_channel();
        let (_oai_cmd_tx, oai_cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let stop_notify = Arc::new(Notify::new());
        let alive = Arc::new(AtomicBool::new(true));

        let loop_handle = tokio::spawn(run_webrtc_loop(
            "thread-timeout-test".to_string(),
            rtc,
            socket,
            local_addr,
            mid,
            dc_id,
            notif_rx,
            audio_rx,
            oai_cmd_rx,
            event_tx,
            stop_notify,
            Arc::clone(&alive),
            1.0,
            1.0,
            DEFAULT_NOISE_GATE_PEAK,
            1.0,
            Duration::from_millis(60),
            1,
            0,
        ));

        let ev = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
            .await
            .expect("timed out waiting for RealtimeEvent::Error")
            .expect("event channel closed");
        match ev {
            RealtimeEvent::Error(msg) => {
                assert!(msg.contains("connect timeout"), "unexpected msg: {msg}");
                assert!(msg.contains("local_candidates=1"), "unexpected msg: {msg}");
                assert!(msg.contains("remote_candidates=0"), "unexpected msg: {msg}");
            }
            other => panic!("expected RealtimeEvent::Error, got {other:?}"),
        }

        tokio::time::timeout(Duration::from_secs(1), loop_handle)
            .await
            .expect("loop did not exit cleanly")
            .expect("loop task panicked");
        assert!(!alive.load(Ordering::SeqCst));
    }

    #[test]
    fn test_opus_encoder_with_gain_boosts_quiet_limits_loud_and_sanitizes() {
        let mut enc_unity = OpusFrameEncoder::new().expect("unity encoder");
        let mut enc_boosted = OpusFrameEncoder::with_gain(3.0).expect("boosted encoder");
        assert!((enc_unity.input_gain() - 1.0).abs() < f32::EPSILON);
        assert!((enc_boosted.input_gain() - 3.0).abs() < f32::EPSILON);

        let enc_nan = OpusFrameEncoder::with_gain(f32::NAN).expect("nan encoder");
        assert!((enc_nan.input_gain() - 3.0).abs() < f32::EPSILON);
        let enc_inf = OpusFrameEncoder::with_gain(f32::INFINITY).expect("inf encoder");
        assert!((enc_inf.input_gain() - 3.0).abs() < f32::EPSILON);
        let enc_high = OpusFrameEncoder::with_gain(20.0).expect("clamped high encoder");
        assert!((enc_high.input_gain() - 8.0).abs() < f32::EPSILON);
        let enc_low = OpusFrameEncoder::with_gain(0.1).expect("clamped low encoder");
        assert!((enc_low.input_gain() - 0.5).abs() < f32::EPSILON);

        // Quiet 16 kHz signal with peak ~250
        let quiet_samples: Vec<i16> = (0..641)
            .map(|i| ((i as f32 * 0.17).sin() * 250.0).round() as i16)
            .collect();
        let quiet_bytes = i16_to_pcm16_le_bytes(&quiet_samples);
        enc_unity.push_pcm16_16k(&quiet_bytes);
        enc_boosted.push_pcm16_16k(&quiet_bytes);

        let unity_peak = enc_unity
            .pending_48k
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        let boosted_peak = enc_boosted
            .pending_48k
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(
            boosted_peak >= unity_peak * 2 && boosted_peak >= 700,
            "expected boosted peak >= 700 and >= 2x unity ({unity_peak}), got {boosted_peak}"
        );

        // Loud signal near full-scale is soft-limited without overflow
        let mut enc_loud = OpusFrameEncoder::with_gain(3.0).expect("loud encoder");
        let loud_bytes = i16_to_pcm16_le_bytes(&[30_000, -30_000, 32_000, -32_000]);
        enc_loud.push_pcm16_16k(&loud_bytes);
        let max_abs = enc_loud
            .pending_48k
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(max_abs > 27_852 && max_abs <= i16::MAX as u16, "got {max_abs}");
    }

    #[test]
    fn test_opus_encoder_with_agc_boosts_quiet_limits_loud_and_gates_silence() {
        // 1. Quiet 16 kHz signal with raw_peak = 200 (like Station 2 VQE)
        let mut enc_agc = OpusFrameEncoder::with_agc(3.0, 40.0).expect("agc encoder");
        assert!((enc_agc.input_gain() - 3.0).abs() < f32::EPSILON);
        assert!((enc_agc.agc_max_gain() - 40.0).abs() < f32::EPSILON);

        let quiet_frame: Vec<i16> = (0..320)
            .map(|i| ((i as f32 * 0.21).sin() * 200.0).round() as i16)
            .collect();
        let quiet_bytes = i16_to_pcm16_le_bytes(&quiet_frame);
        for _ in 0..8 {
            enc_agc.pending_48k.clear();
            enc_agc.push_pcm16_16k(&quiet_bytes);
        }
        let boosted_peak = enc_agc
            .pending_48k
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(
            (6_000..=10_500).contains(&boosted_peak),
            "expected AGC boosted peak in 6000..=10500, got {boosted_peak}"
        );

        // 2. Loud signal raw_peak = 16000 after quiet boost must NOT clip and must attenuate quickly
        let loud_frame: Vec<i16> = (0..320)
            .map(|i| ((i as f32 * 0.21).sin() * 16_000.0).round() as i16)
            .collect();
        let loud_bytes = i16_to_pcm16_le_bytes(&loud_frame);
        enc_agc.pending_48k.clear();
        enc_agc.push_pcm16_16k(&loud_bytes);
        let first_loud_peak = enc_agc
            .pending_48k
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(
            first_loud_peak <= i16::MAX as u16 && first_loud_peak <= 27_000,
            "expected first loud frame protected <= 27000, got {first_loud_peak}"
        );

        // 3. Pure silence / noise (raw_peak = 15 < 35) must NOT climb to 40x
        let mut enc_silence = OpusFrameEncoder::with_agc(3.0, 40.0).expect("silence encoder");
        let silence_frame: Vec<i16> = (0..320)
            .map(|i| if i % 2 == 0 { 15 } else { -15 })
            .collect();
        let silence_bytes = i16_to_pcm16_le_bytes(&silence_frame);
        for _ in 0..15 {
            enc_silence.pending_48k.clear();
            enc_silence.push_pcm16_16k(&silence_bytes);
        }
        assert!(
            enc_silence.current_gain() <= 3.1,
            "expected silence gain to stay near base 3.0, got {}",
            enc_silence.current_gain()
        );
    }

    #[test]
    fn test_forward_codex_notification_parses_steps_and_reasoning() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let alive = AtomicBool::new(true);
        let mut seen_delegations = VecDeque::new();

        // 1. handoff -> DelegationStarted + StepStarted (deduped across ItemAdded/ItemStarted)
        forward_codex_notification(
            RealtimeNotification::ItemAdded {
                thread_id: "t1".into(),
                item: serde_json::json!({
                    "id": "item-ho-1",
                    "type": "handoff",
                    "goal": "Найти расписание поездов"
                }),
            },
            "t1",
            &tx,
            &alive,
            &mut seen_delegations,
        );
        forward_codex_notification(
            RealtimeNotification::ItemStarted {
                thread_id: "t1".into(),
                item: serde_json::json!({
                    "id": "item-ho-1",
                    "type": "handoff",
                    "goal": "Найти расписание поездов"
                }),
            },
            "t1",
            &tx,
            &alive,
            &mut seen_delegations,
        );
        assert!(matches!(
            rx.try_recv().unwrap(),
            RealtimeEvent::DelegationStarted { step_id } if step_id == "item-ho-1"
        ));
        match rx.try_recv().unwrap() {
            RealtimeEvent::StepStarted { step_id, label, detail, .. } => {
                assert_eq!(step_id, "item-ho-1");
                assert_eq!(label, "Передача в Codex");
                assert_eq!(detail.as_deref(), Some("Найти расписание поездов"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        // Second notification for the same step_id must NOT emit a duplicate DelegationStarted
        assert!(matches!(
            rx.try_recv().unwrap(),
            RealtimeEvent::StepStarted { step_id, .. } if step_id == "item-ho-1"
        ));
        // Failed handoff completion must emit DelegationFailed + failed StepCompleted
        forward_codex_notification(
            RealtimeNotification::ItemCompleted {
                thread_id: "t1".into(),
                item: serde_json::json!({
                    "id": "item-ho-1",
                    "type": "handoff",
                    "status": "failed"
                }),
            },
            "t1",
            &tx,
            &alive,
            &mut seen_delegations,
        );
        assert!(matches!(
            rx.try_recv().unwrap(),
            RealtimeEvent::DelegationFailed { step_id } if step_id == "item-ho-1"
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            RealtimeEvent::StepCompleted { step_id, is_failed: true, .. } if step_id == "item-ho-1"
        ));

        // 1b. Canonical v3 turnInputAccepted + failed completion -> DelegationStarted / DelegationFailed
        forward_codex_notification(
            RealtimeNotification::ItemStarted {
                thread_id: "t1".into(),
                item: serde_json::json!({
                    "id": "item-tia-1",
                    "type": "turnInputAccepted",
                    "text": "Проверь погоду"
                }),
            },
            "t1",
            &tx,
            &alive,
            &mut seen_delegations,
        );
        assert!(matches!(
            rx.try_recv().unwrap(),
            RealtimeEvent::DelegationStarted { step_id } if step_id == "item-tia-1"
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            RealtimeEvent::StepStarted { step_id, label, .. }
                if step_id == "item-tia-1" && label == "Передача в Codex"
        ));
        forward_codex_notification(
            RealtimeNotification::ItemCompleted {
                thread_id: "t1".into(),
                item: serde_json::json!({
                    "id": "item-tia-1",
                    "type": "turnInputAccepted",
                    "status": "failed"
                }),
            },
            "t1",
            &tx,
            &alive,
            &mut seen_delegations,
        );
        assert!(matches!(
            rx.try_recv().unwrap(),
            RealtimeEvent::DelegationFailed { step_id } if step_id == "item-tia-1"
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            RealtimeEvent::StepCompleted { step_id, is_failed: true, .. } if step_id == "item-tia-1"
        ));

        // 2. web_search_call started + completed
        forward_codex_notification(
            RealtimeNotification::ItemAdded {
                thread_id: "t1".into(),
                item: serde_json::json!({
                    "id": "ws-1",
                    "type": "web_search_call",
                    "action": { "type": "search", "query": "погода в Москве" }
                }),
            },
            "t1",
            &tx,
            &alive,
            &mut seen_delegations,
        );
        match rx.try_recv().unwrap() {
            RealtimeEvent::StepStarted { step_id, label, detail, .. } => {
                assert_eq!(step_id, "ws-1");
                assert_eq!(label, "Поиск в сети");
                assert_eq!(detail.as_deref(), Some("«погода в Москве»"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // 3. mcp_call started + completed
        forward_codex_notification(
            RealtimeNotification::ItemStarted {
                thread_id: "t1".into(),
                item: serde_json::json!({
                    "id": "mcp-1",
                    "type": "mcp_call",
                    "name": "custom_search",
                    "arguments": "{\"query\":\"engram\"}"
                }),
            },
            "t1",
            &tx,
            &alive,
            &mut seen_delegations,
        );
        match rx.try_recv().unwrap() {
            RealtimeEvent::StepStarted { step_id, label, detail, .. } => {
                assert_eq!(step_id, "mcp-1");
                assert_eq!(label, "MCP: custom_search");
                assert_eq!(detail.as_deref(), Some("engram"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // 4. function_call completed with error
        forward_codex_notification(
            RealtimeNotification::ItemCompleted {
                thread_id: "t1".into(),
                item: serde_json::json!({
                    "id": "fn-1",
                    "type": "function_call",
                    "name": "get_weather",
                    "status": "failed"
                }),
            },
            "t1",
            &tx,
            &alive,
            &mut seen_delegations,
        );
        match rx.try_recv().unwrap() {
            RealtimeEvent::StepCompleted { step_id, label, is_failed, .. } => {
                assert_eq!(step_id, "fn-1");
                assert_eq!(label, "Инструмент: get_weather");
                assert!(is_failed);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // 5. reasoning item emits ReasoningDelta + StepStarted
        forward_codex_notification(
            RealtimeNotification::ItemAdded {
                thread_id: "t1".into(),
                item: serde_json::json!({
                    "id": "rs-1",
                    "type": "reasoning",
                    "summary": [{ "text": "Сначала проверю погоду." }]
                }),
            },
            "t1",
            &tx,
            &alive,
            &mut seen_delegations,
        );
        match rx.try_recv().unwrap() {
            RealtimeEvent::ReasoningDelta(txt) => assert_eq!(txt, "Сначала проверю погоду."),
            other => panic!("unexpected event: {other:?}"),
        }
        match rx.try_recv().unwrap() {
            RealtimeEvent::StepStarted { kind, label, .. } => {
                assert_eq!(kind, ThinkingStepKind::Reasoning);
                assert_eq!(label, "Обдумывание");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn test_downsample_48k_to_24k_wav_and_encoder_bounds() {
        // 960 samples @ 48 kHz (20 ms, 1920 bytes) -> 480 samples @ 24 kHz (960 bytes)
        let samples_48k: Vec<i16> = (0..OPUS_FRAME_SAMPLES_48K)
            .map(|i| if i % 2 == 0 { 1000 } else { 2000 })
            .collect();
        let bytes_48k = i16_to_pcm16_le_bytes(&samples_48k);
        let bytes_24k = downsample_48k_to_24k_pcm16_bytes(&bytes_48k);
        assert_eq!(bytes_24k.len(), bytes_48k.len() / 2);
        let samples_24k = pcm16_le_bytes_to_i16(&bytes_24k);
        assert_eq!(samples_24k.len(), OPUS_FRAME_SAMPLES_48K / 2);
        assert!(samples_24k.iter().all(|&s| s == 1500));

        // Verify streaming WAV header for 24 kHz PCM16 mono
        let wav_hdr = crate::wav::make_streaming_wav_header(REALTIME_STREAM_SAMPLE_RATE, 1, 2);
        assert_eq!(wav_hdr.len(), 44);
        assert_eq!(&wav_hdr[0..4], b"RIFF");
        assert_eq!(&wav_hdr[8..12], b"WAVE");
        let sr = u32::from_le_bytes([wav_hdr[24], wav_hdr[25], wav_hdr[26], wav_hdr[27]]);
        assert_eq!(sr, 24_000);
        let byte_rate = u32::from_le_bytes([wav_hdr[28], wav_hdr[29], wav_hdr[30], wav_hdr[31]]);
        assert_eq!(byte_rate, 48_000);

        // Verify encoder noise gate default & pending buffer trim
        let mut enc = OpusFrameEncoder::with_agc(3.0, 24.0).expect("opus encoder");
        assert_eq!(enc.noise_gate_peak(), DEFAULT_NOISE_GATE_PEAK);
        assert_eq!(DEFAULT_NOISE_GATE_PEAK, 55);
        assert_eq!(MAX_CONNECT_AUDIO_BUFFER_SAMPLES_48K, 144_000);
        let chunk_16k = i16_to_pcm16_le_bytes(&vec![500i16; 60_000]); // 3.75s @ 16kHz -> ~180k samples @ 48kHz
        enc.push_pcm16_16k(&chunk_16k);
        assert!(enc.pending_samples_len() > MAX_CONNECT_AUDIO_BUFFER_SAMPLES_48K);
        let dropped = enc.trim_pending_to_max_samples(MAX_CONNECT_AUDIO_BUFFER_SAMPLES_48K);
        assert!(dropped > 0);
        assert_eq!(enc.pending_samples_len(), MAX_CONNECT_AUDIO_BUFFER_SAMPLES_48K);
    }

    #[test]
    fn test_connect_audio_buffer_preserves_up_to_3s_and_trims_only_excess() {
        assert_eq!(MAX_CONNECT_AUDIO_BUFFER_SAMPLES_48K, 144_000);

        // 1. 2.5 s @ 16 kHz (40_001 samples -> 120_000 samples @ 48 kHz <= 144_000) must be kept intact
        let mut enc = OpusFrameEncoder::with_agc_and_noise_gate(3.0, 24.0, 55).expect("encoder");
        let audio_2_5s: Vec<i16> = (0..40_001)
            .map(|i| ((i as f32 * 0.15).sin() * 141.0).round() as i16)
            .collect();
        for chunk in audio_2_5s.chunks(320) {
            enc.push_pcm16_16k(&i16_to_pcm16_le_bytes(chunk));
        }
        assert_eq!(enc.pending_samples_len(), 120_000);
        let dropped_under = enc.trim_pending_to_max_samples(MAX_CONNECT_AUDIO_BUFFER_SAMPLES_48K);
        assert_eq!(dropped_under, 0, "2.5s cold-start buffer must not drop any samples");
        assert_eq!(enc.pending_samples_len(), 120_000);

        // Draining via pop_opus_frame yields all 125 frames (2.5s / 20ms)
        let mut drained_frames = 0usize;
        while let Some(frame) = enc.pop_opus_frame().expect("pop frame") {
            assert!(!frame.is_empty());
            drained_frames += 1;
        }
        assert_eq!(drained_frames, 125);

        // 2. 3.5 s @ 16 kHz (56_001 samples -> 168_000 samples @ 48 kHz > 144_000) trims only 0.5s excess
        let mut enc_over =
            OpusFrameEncoder::with_agc_and_noise_gate(3.0, 24.0, 55).expect("encoder");
        let audio_3_5s: Vec<i16> = (0..56_001)
            .map(|i| ((i as f32 * 0.15).sin() * 141.0).round() as i16)
            .collect();
        enc_over.push_pcm16_16k(&i16_to_pcm16_le_bytes(&audio_3_5s));
        assert_eq!(enc_over.pending_samples_len(), 168_000);
        let dropped_over =
            enc_over.trim_pending_to_max_samples(MAX_CONNECT_AUDIO_BUFFER_SAMPLES_48K);
        assert_eq!(dropped_over, 24_000);
        assert_eq!(
            enc_over.pending_samples_len(),
            MAX_CONNECT_AUDIO_BUFFER_SAMPLES_48K
        );

        // clear_pending resets the buffered audio completely
        enc_over.clear_pending();
        assert_eq!(enc_over.pending_samples_len(), 0);
    }

    #[test]
    fn test_agc_quiet_station2_speech_boost_and_room_noise_gate() {
        // 1. Quiet Station 2 speech (raw_peak = 141) with noise_gate_peak=55 and agc_max_gain=24.0
        //    boosts cleanly to ~-19.7 dBFS (~3384 peak) without clipping
        let mut enc_speech =
            OpusFrameEncoder::with_agc_and_noise_gate(3.0, 24.0, 55).expect("speech encoder");
        assert_eq!(enc_speech.noise_gate_peak(), 55);
        assert!((enc_speech.agc_max_gain() - 24.0).abs() < f32::EPSILON);

        let quiet_speech: Vec<i16> = (0..320)
            .map(|i| ((i as f32 * 0.21).sin() * 141.0).round() as i16)
            .collect();
        let quiet_bytes = i16_to_pcm16_le_bytes(&quiet_speech);
        for _ in 0..8 {
            enc_speech.pending_48k.clear();
            enc_speech.push_pcm16_16k(&quiet_bytes);
        }
        let boosted_peak = enc_speech
            .pending_48k
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(
            (2_800..=3_600).contains(&boosted_peak),
            "expected quiet speech (raw_peak=141) boosted to 2800..=3600 (~-19.7 dBFS), got {boosted_peak}"
        );
        assert!(
            enc_speech.current_gain() >= 20.0 && enc_speech.current_gain() <= 24.1,
            "expected AGC gain near 24.0, got {}",
            enc_speech.current_gain()
        );

        // Sudden loud frame after quiet speech must stay soft-limited without clipping
        let loud_speech: Vec<i16> = (0..320)
            .map(|i| ((i as f32 * 0.21).sin() * 16_000.0).round() as i16)
            .collect();
        enc_speech.pending_48k.clear();
        enc_speech.push_pcm16_16k(&i16_to_pcm16_le_bytes(&loud_speech));
        let loud_peak = enc_speech
            .pending_48k
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(
            loud_peak <= 27_000 && loud_peak <= i16::MAX as u16,
            "expected loud frame soft-limited <= 27000, got {loud_peak}"
        );

        // 2. Room background noise (raw_peak = 25 <= 25 < 55) must NOT trigger AGC boost
        let mut enc_noise =
            OpusFrameEncoder::with_agc_and_noise_gate(3.0, 24.0, 55).expect("noise encoder");
        let room_noise: Vec<i16> = (0..320)
            .map(|i| if i % 2 == 0 { 25 } else { -25 })
            .collect();
        let noise_bytes = i16_to_pcm16_le_bytes(&room_noise);
        for _ in 0..15 {
            enc_noise.pending_48k.clear();
            enc_noise.push_pcm16_16k(&noise_bytes);
        }
        let noise_boosted_peak = enc_noise
            .pending_48k
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(
            enc_noise.current_gain() <= 3.1,
            "expected room noise AGC gain to remain near base 3.0, got {}",
            enc_noise.current_gain()
        );
        assert!(
            noise_boosted_peak <= 80,
            "expected room noise peak <= 80, got {noise_boosted_peak}"
        );
    }

    #[test]
    fn test_send_response_cancel_is_noop_for_codex_realtime_v3() {
        let codex = CodexRpcClient::new(crate::config::CodexConfig::default(), None, None);
        let (audio_tx, _audio_rx) = mpsc::unbounded_channel();
        let (oai_cmd_tx, mut oai_cmd_rx) = mpsc::unbounded_channel();
        let (_event_tx, event_rx) = mpsc::unbounded_channel();
        let session = RealtimeWebRtcSession {
            thread_id: "thr-cancel-noop".to_string(),
            codex,
            audio_tx,
            oai_cmd_tx,
            event_rx: Mutex::new(Some(event_rx)),
            stop_notify: Arc::new(Notify::new()),
            alive: Arc::new(AtomicBool::new(true)),
            loop_task: Mutex::new(None),
        };

        assert!(session.send_response_cancel().is_ok());
        assert!(
            oai_cmd_rx.try_recv().is_err(),
            "Codex Realtime v3 must NOT enqueue response.cancel on oai-events DataChannel"
        );
        assert!(session.is_alive());
    }

    #[test]
    fn test_trim_leading_silence_and_backlog_catchup_pacing() {
        // 1. 1.5s room noise (raw_peak = 25 < noise_gate_peak = 55) + 0.5s quiet speech (raw_peak = 141)
        let mut enc = OpusFrameEncoder::with_agc_and_noise_gate(3.0, 24.0, 55).expect("encoder");
        let room_noise_frame = i16_to_pcm16_le_bytes(
            &(0..320)
                .map(|i| if i % 2 == 0 { 25 } else { -25 })
                .collect::<Vec<i16>>(),
        );
        let quiet_speech_frame = i16_to_pcm16_le_bytes(
            &(0..320)
                .map(|i| ((i as f32 * 0.21).sin() * 141.0).round() as i16)
                .collect::<Vec<i16>>(),
        );
        // 75 frames * 20 ms = 1.5 s of room noise
        for _ in 0..75 {
            enc.push_pcm16_16k(&room_noise_frame);
        }
        // 25 frames * 20 ms = 0.5 s of quiet speech
        for _ in 0..25 {
            enc.push_pcm16_16k(&quiet_speech_frame);
        }
        let len_before = enc.pending_samples_len();
        assert!(len_before >= 95_000, "expected ~2.0s buffered, got {len_before}");

        let dropped = enc.trim_leading_silence(CONNECT_LEADING_SILENCE_PREROLL_SAMPLES_48K);
        // Should drop ~1.25s (~60_000 samples) of leading room noise, leaving ~0.25s pre-roll + 0.5s speech (~36_000)
        assert!(
            dropped >= 55_000 && dropped <= 63_000,
            "expected ~1.25s leading silence trimmed, dropped={dropped}"
        );
        let remaining = enc.pending_samples_len();
        assert!(
            remaining >= 33_000 && remaining <= 40_000,
            "expected ~250ms pre-roll + 500ms speech remaining, got {remaining}"
        );

        // 2. All-silence buffer (2.0s of room noise) trims down to exactly 250ms pre-roll
        let mut enc_silent =
            OpusFrameEncoder::with_agc_and_noise_gate(3.0, 24.0, 55).expect("silent encoder");
        for _ in 0..100 {
            enc_silent.push_pcm16_16k(&room_noise_frame);
        }
        let dropped_all =
            enc_silent.trim_leading_silence(CONNECT_LEADING_SILENCE_PREROLL_SAMPLES_48K);
        assert!(dropped_all > 80_000);
        assert_eq!(
            enc_silent.pending_samples_len(),
            CONNECT_LEADING_SILENCE_PREROLL_SAMPLES_48K
        );

        // 3. Catch-up drain pacing: 5 ms (4x) when > 3 frames, 20 ms (1x) when <= 3 frames
        assert_eq!(next_opus_frame_interval_ms(0), 20);
        assert_eq!(next_opus_frame_interval_ms(3 * OPUS_FRAME_SAMPLES_48K), 20);
        assert_eq!(next_opus_frame_interval_ms(3 * OPUS_FRAME_SAMPLES_48K + 1), 5);
        assert_eq!(next_opus_frame_interval_ms(120_000), 5);
    }

    #[test]
    fn test_agc_hold_preserves_quiet_station2_consonants_and_gates_room_noise() {
        // Real Station 2 VQE quiet utterance ("ну так что"): raw_peak = 113, agc_max_gain = 48.0
        let mut enc = OpusFrameEncoder::with_agc_and_noise_gate(3.0, 48.0, 55).expect("encoder");
        let quiet_vowel: Vec<i16> = (0..512)
            .map(|i| ((i as f32 * 0.21).sin() * 113.0).round() as i16)
            .collect();
        let vowel_bytes = i16_to_pcm16_le_bytes(&quiet_vowel);

        // First syllable must boost quickly instead of staying quiet
        enc.push_pcm16_16k(&vowel_bytes);
        let first_frame_peak = enc
            .pending_48k
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(
            first_frame_peak >= 3_500,
            "first quiet speech frame (raw_peak=113) must boost >= 3500 immediately, got {first_frame_peak}"
        );
        for _ in 0..3 {
            enc.pending_48k.clear();
            enc.push_pcm16_16k(&vowel_bytes);
        }
        let steady_gain = enc.current_gain();
        assert!(
            steady_gain >= 45.0,
            "steady AGC gain on raw_peak=113 should reach >= 45.0, got {steady_gain}"
        );

        // Quiet consonant frame (raw_peak = 36 < noise_gate_peak=55, >= hold floor 27) during hold
        // must keep AGC gain instead of collapsing to base 3.0x
        let consonant: Vec<i16> = (0..512)
            .map(|i| ((i as f32 * 0.31).sin() * 36.0).round() as i16)
            .collect();
        enc.pending_48k.clear();
        enc.push_pcm16_16k(&i16_to_pcm16_le_bytes(&consonant));
        let consonant_peak = enc
            .pending_48k
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(
            consonant_peak >= 1_400,
            "quiet consonant during AGC hold must stay audible (>=1400), got {consonant_peak}"
        );
        assert!(
            (enc.current_gain() - steady_gain).abs() < 0.01,
            "AGC gain must hold across inter-syllable consonant"
        );

        // Pure room background noise (raw_peak = 20 < hold floor 27) during hold must NOT be
        // amplified by 48x, while still preserving held gain for the next word
        let room_noise: Vec<i16> = (0..512).map(|i| if i % 2 == 0 { 20 } else { -20 }).collect();
        let noise_bytes = i16_to_pcm16_le_bytes(&room_noise);
        enc.pending_48k.clear();
        enc.push_pcm16_16k(&noise_bytes);
        let noise_peak = enc
            .pending_48k
            .iter()
            .skip(3)
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(
            noise_peak <= 75,
            "room noise between words must remain gated at base gain (<=75), got {noise_peak}"
        );
        assert!(
            (enc.current_gain() - steady_gain).abs() < 0.01,
            "brief pause between words must keep held gain ready for next word"
        );

        // After hold expires (>450 ms of silence = >15 frames of 32 ms), gain slowly releases back
        for _ in 0..40 {
            enc.pending_48k.clear();
            enc.push_pcm16_16k(&noise_bytes);
        }
        assert!(
            enc.current_gain() < steady_gain * 0.5,
            "AGC gain should release smoothly after hold expires, got {}",
            enc.current_gain()
        );
    }

    #[test]
    fn test_stale_sdp_mid_and_requested_close_helpers() {
        let offer_sdp = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:0a1\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=mid:1b2\r\n";
        let offer_mids = extract_sdp_mids(offer_sdp);
        assert_eq!(offer_mids, vec!["0a1".to_string(), "1b2".to_string()]);

        let matching_answer = "v=0\r\na=mid:0a1\r\na=mid:1b2\r\n";
        let stale_answer = "v=0\r\na=mid:pc9\r\n";
        assert!(sdp_answer_matches_offer_mids(matching_answer, &offer_mids));
        assert!(!sdp_answer_matches_offer_mids(stale_answer, &offer_mids));

        assert!(is_stale_requested_close(Some("requested")));
        assert!(is_stale_requested_close(Some("Requested")));
        assert!(!is_stale_requested_close(Some("error")));
        assert!(!is_stale_requested_close(Some("timeout")));
        assert!(!is_stale_requested_close(None));
    }

    #[tokio::test]
    async fn test_start_ignores_stale_requested_close_and_mismatched_sdp() {
        use crate::codex::rpc_client::CodexTransport;
        use crate::config::CodexConfig;
        use async_trait::async_trait;
        use serde_json::json;
        use str0m::change::SdpOffer;

        struct StaleRaceTransport {
            inbound_tx: mpsc::UnboundedSender<Option<Value>>,
            inbound_rx: Mutex<mpsc::UnboundedReceiver<Option<Value>>>,
        }

        impl StaleRaceTransport {
            fn new() -> Arc<Self> {
                let (inbound_tx, inbound_rx) = mpsc::unbounded_channel();
                Arc::new(Self {
                    inbound_tx,
                    inbound_rx: Mutex::new(inbound_rx),
                })
            }
        }

        #[async_trait]
        impl CodexTransport for StaleRaceTransport {
            async fn start(&self) -> Result<()> {
                Ok(())
            }
            async fn send(&self, msg: Value) -> Result<()> {
                if let Some(id) = msg.get("id").cloned() {
                    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    let result = match method {
                        "initialize" => json!({ "capabilities": {} }),
                        "account/read" => json!({
                            "account": { "type": "chatgpt", "email": "test@example.com" },
                            "requiresOpenaiAuth": false
                        }),
                        "thread/realtime/start" => {
                            let offer_sdp = msg
                                .pointer("/params/transport/sdp")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let thread_id = msg
                                .pointer("/params/threadId")
                                .and_then(|v| v.as_str())
                                .unwrap_or("thr-race")
                                .to_string();
                            let tx = self.inbound_tx.clone();
                            // Produce a valid str0m SDP answer for the actual offer.
                            let mut remote_rtc = Rtc::new(Instant::now());
                            let offer = SdpOffer::from_sdp_string(&offer_sdp).expect("valid offer");
                            let valid_answer = remote_rtc
                                .sdp_api()
                                .accept_offer(offer)
                                .expect("accept offer")
                                .to_sdp_string();
                            tokio::spawn(async move {
                                // 1. Stale closed(requested) from previous session on same thread
                                let _ = tx.send(Some(json!({
                                    "jsonrpc": "2.0",
                                    "method": "thread/realtime/closed",
                                    "params": { "threadId": thread_id, "reason": "requested" }
                                })));
                                // 2. Stale SDP answer from a previous offer with unknown mid pc9
                                let _ = tx.send(Some(json!({
                                    "jsonrpc": "2.0",
                                    "method": "thread/realtime/sdp",
                                    "params": {
                                        "threadId": thread_id,
                                        "sdp": "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:pc9\r\n"
                                    }
                                })));
                                // 3. Matching SDP answer for our current offer
                                let _ = tx.send(Some(json!({
                                    "jsonrpc": "2.0",
                                    "method": "thread/realtime/sdp",
                                    "params": {
                                        "threadId": thread_id,
                                        "sdp": valid_answer
                                    }
                                })));
                            });
                            json!({})
                        }
                        "thread/realtime/stop" => json!({}),
                        _ => json!({}),
                    };
                    let _ = self.inbound_tx.send(Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result
                    })));
                }
                Ok(())
            }
            async fn receive(&self) -> Result<Option<Value>> {
                Ok(self.inbound_rx.lock().await.recv().await.flatten())
            }
            async fn close(&self) -> Result<()> {
                let _ = self.inbound_tx.send(None);
                Ok(())
            }
        }

        let transport = StaleRaceTransport::new();
        let client = CodexRpcClient::new(
            CodexConfig::default(),
            None,
            Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
        );
        assert!(client.start().await.expect("codex start"));

        let session = RealtimeWebRtcSession::start_with_connect_timeout(
            Arc::clone(&client),
            "thr-race".to_string(),
            None,
            3.0,
            24.0,
            55,
            3.0,
            Duration::from_secs(5),
        )
        .await
        .expect("start should ignore stale closed(requested) and mismatched SDP answer");

        assert!(session.is_alive());
        session.shutdown().await;
    }

    #[test]
    fn test_opus_encoder_bypass_agc_keeps_unity_gain_for_web_mic() {
        let mut enc = OpusFrameEncoder::with_agc_and_noise_gate(3.0, 48.0, 55).unwrap();
        assert!(!enc.is_bypass_agc());

        // Typical browser/phone mic background hum (peak = 200 > Station 2 noise_gate_peak = 55)
        let web_room_noise: Vec<i16> = (0..320)
            .map(|i| if i % 2 == 0 { 200 } else { -200 })
            .collect();
        let web_noise_bytes = i16_to_pcm16_le_bytes(&web_room_noise);

        // With AGC bypass enabled (Web Live Voice), encoder stays at unity gain (1.0)
        // so browser room noise is never boosted 48x into speech-level noise.
        enc.set_bypass_agc(true);
        assert!(enc.is_bypass_agc());
        enc.push_pcm16_16k(&web_noise_bytes);
        assert!(
            (enc.current_gain() - 1.0).abs() < 1e-4,
            "bypass_agc must keep gain at 1.0, got {}",
            enc.current_gain()
        );
        let max_out_bypass = enc
            .pending_48k
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(
            max_out_bypass <= 250,
            "bypass_agc must not amplify browser background noise, got peak={max_out_bypass}"
        );

        // Disabling bypass restores Station 2 AGC for quiet VQE audio.
        enc.clear_pending();
        enc.set_bypass_agc(false);
        assert!(!enc.is_bypass_agc());
        enc.push_pcm16_16k(&web_noise_bytes);
        assert!(
            enc.current_gain() > 10.0,
            "Station 2 AGC should boost peak=200 when bypass_agc=false, got {}",
            enc.current_gain()
        );
    }
}
