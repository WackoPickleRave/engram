use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::config::{MlWorkerConfig, VoiceConfig, VoiceLocalSettings};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VadState {
    WaitingSpeech,
    Speaking,
    SpeechEnded,
    NoSpeechTimeout,
    MaxDurationReached,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VadDecision {
    pub state: VadState,
    pub speech_prob: f64,
    #[serde(default)]
    pub should_finalize: bool,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SttResult {
    pub text: String,
    pub engine: String,
    pub latency_ms: f64,
    #[serde(default = "default_lang")]
    pub language: String,
}

fn default_lang() -> String {
    "ru".to_string()
}

#[derive(Debug, Clone)]
pub struct TtsAudio {
    pub pcm16: Vec<u8>,
    pub sample_rate: u32,
    pub engine: String,
    pub latency_ms: f64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MlVadHealth {
    pub backend: String,
    #[serde(default)]
    pub ready: bool,
    #[serde(default)]
    pub detail: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MlSttHealth {
    pub engine: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub detail: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MlTtsHealth {
    pub engine: String,
    #[serde(default)]
    pub speaker: String,
    #[serde(default = "default_tts_sr")]
    pub sample_rate: u32,
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub detail: String,
}

fn default_tts_sr() -> u32 {
    44100
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MlReadyzResponse {
    pub ready: bool,
    pub status: String,
    pub vad: MlVadHealth,
    pub stt: MlSttHealth,
    pub tts: MlTtsHealth,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MlConfigReloadResponse {
    pub ok: bool,
    pub stt: MlSttHealth,
    pub tts: MlTtsHealth,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct VadResetOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_speech_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub silence_end_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_speech_timeout_sec: Option<f32>,
}

#[derive(Debug, Clone, Serialize)]
struct VadResetPayload<'a> {
    session_id: &'a str,
    #[serde(flatten)]
    opts: VadResetOptions,
}

#[async_trait]
pub trait MlBackend: Send + Sync + 'static {
    async fn healthz(&self) -> Result<bool>;
    async fn readyz(&self) -> Result<MlReadyzResponse>;
    async fn vad_reset(&self, session_id: &str) -> Result<()>;
    async fn vad_reset_with_options(&self, session_id: &str, _opts: VadResetOptions) -> Result<()> {
        self.vad_reset(session_id).await
    }
    async fn vad_frame(&self, session_id: &str, pcm16: &[u8]) -> Result<VadDecision>;
    async fn stt_transcribe(&self, pcm16: &[u8], sample_rate: u32) -> Result<SttResult>;
    async fn tts_synthesize(&self, text: &str) -> Result<TtsAudio>;
    fn tts_sample_rate(&self) -> u32;
    async fn reload_config(
        &self,
        _settings: &VoiceLocalSettings,
    ) -> Result<MlConfigReloadResponse> {
        Err(anyhow!("reload_config not supported by this ML backend"))
    }
}

fn default_engine_sample_rate(engine: &str) -> u32 {
    match engine.trim().to_ascii_lowercase().as_str() {
        "silero" => 24000,
        "piper" => 22050,
        _ => 44100,
    }
}

pub struct HttpMlClient {
    base_url: String,
    client: Client,
    vad_timeout: Duration,
    ml_timeout: Duration,
    tts_sample_rate: AtomicU32,
}

impl HttpMlClient {
    pub fn new(ml_cfg: &MlWorkerConfig, voice_cfg: &VoiceConfig) -> Result<Self> {
        let client = Client::builder()
            .http1_only()
            .pool_idle_timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(8)
            .tcp_nodelay(true)
            .build()?;
        Ok(Self {
            base_url: ml_cfg.url.trim_end_matches('/').to_string(),
            client,
            vad_timeout: Duration::from_secs_f64(ml_cfg.vad_timeout_sec.max(0.5)),
            ml_timeout: Duration::from_secs_f64(ml_cfg.timeout_sec.max(1.0)),
            tts_sample_rate: AtomicU32::new(default_engine_sample_rate(&voice_cfg.tts_engine)),
        })
    }

    pub async fn reload_config(
        &self,
        settings: &VoiceLocalSettings,
    ) -> Result<MlConfigReloadResponse> {
        let resp = self
            .client
            .post(format!("{}/v1/config/reload", self.base_url))
            .timeout(self.ml_timeout)
            .json(&serde_json::json!({
                "stt": &settings.stt,
                "tts": &settings.tts,
            }))
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "ML worker /v1/config/reload HTTP {status}: {text}"
            ));
        }
        let parsed: MlConfigReloadResponse = resp.json().await?;
        if parsed.tts.sample_rate > 0 {
            self.tts_sample_rate
                .store(parsed.tts.sample_rate, Ordering::Relaxed);
        }
        Ok(parsed)
    }
}

#[async_trait]
impl MlBackend for HttpMlClient {
    async fn healthz(&self) -> Result<bool> {
        let resp = self
            .client
            .get(format!("{}/healthz", self.base_url))
            .timeout(self.vad_timeout)
            .send()
            .await?;
        Ok(resp.status().is_success())
    }

    async fn readyz(&self) -> Result<MlReadyzResponse> {
        let resp = self
            .client
            .get(format!("{}/readyz", self.base_url))
            .timeout(self.vad_timeout)
            .send()
            .await?;
        let parsed: MlReadyzResponse = resp.json().await?;
        if parsed.tts.sample_rate > 0 {
            self.tts_sample_rate
                .store(parsed.tts.sample_rate, Ordering::Relaxed);
        }
        Ok(parsed)
    }

    async fn vad_reset(&self, session_id: &str) -> Result<()> {
        self.vad_reset_with_options(session_id, VadResetOptions::default())
            .await
    }

    async fn vad_reset_with_options(&self, session_id: &str, opts: VadResetOptions) -> Result<()> {
        let payload = VadResetPayload { session_id, opts };
        let resp = self
            .client
            .post(format!("{}/v1/vad/reset", self.base_url))
            .timeout(self.vad_timeout)
            .json(&payload)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow!("ML worker /v1/vad/reset HTTP {status}: {text}"));
        }
        Ok(())
    }

    async fn vad_frame(&self, session_id: &str, pcm16: &[u8]) -> Result<VadDecision> {
        let resp = self
            .client
            .post(format!("{}/v1/vad/frame", self.base_url))
            .query(&[("session_id", session_id)])
            .header("Content-Type", "application/octet-stream")
            .timeout(self.vad_timeout)
            .body(pcm16.to_vec())
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow!("ML worker /v1/vad/frame HTTP {status}: {text}"));
        }
        Ok(resp.json().await?)
    }

    async fn stt_transcribe(&self, pcm16: &[u8], sample_rate: u32) -> Result<SttResult> {
        let resp = self
            .client
            .post(format!("{}/v1/stt/transcribe", self.base_url))
            .header("Content-Type", "application/octet-stream")
            .header("X-Sample-Rate", sample_rate.to_string())
            .timeout(self.ml_timeout)
            .body(pcm16.to_vec())
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "ML worker /v1/stt/transcribe HTTP {status}: {text}"
            ));
        }
        Ok(resp.json().await?)
    }

    async fn tts_synthesize(&self, text: &str) -> Result<TtsAudio> {
        let started = Instant::now();
        let resp = self
            .client
            .post(format!("{}/v1/tts/synthesize", self.base_url))
            .timeout(self.ml_timeout)
            .json(&serde_json::json!({ "text": text }))
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let err_body = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "ML worker /v1/tts/synthesize HTTP {status}: {err_body}"
            ));
        }
        let sample_rate = resp
            .headers()
            .get("x-sample-rate")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or_else(|| self.tts_sample_rate());
        let engine = resp
            .headers()
            .get("x-engine")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("ml-worker")
            .to_string();
        self.tts_sample_rate.store(sample_rate, Ordering::Relaxed);
        let pcm16 = resp.bytes().await?.to_vec();
        // Wall-clock delay from sending the chunk to TTS until synthesized bytes arrive.
        let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(TtsAudio {
            pcm16,
            sample_rate,
            engine,
            latency_ms,
        })
    }

    fn tts_sample_rate(&self) -> u32 {
        self.tts_sample_rate.load(Ordering::Relaxed)
    }

    async fn reload_config(
        &self,
        settings: &VoiceLocalSettings,
    ) -> Result<MlConfigReloadResponse> {
        HttpMlClient::reload_config(self, settings).await
    }
}

/// Deterministic in-memory mock ML backend for `ENGRAM_ML_MOCK=1` and tests.
struct MockVadSession {
    pending: Vec<u8>,
    elapsed_ms: f64,
    speech_accum_ms: f64,
    silence_accum_ms: f64,
    speech_started: bool,
    finalized: bool,
}

impl Default for MockVadSession {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            elapsed_ms: 0.0,
            speech_accum_ms: 0.0,
            silence_accum_ms: 0.0,
            speech_started: false,
            finalized: false,
        }
    }
}

pub struct MockMlClient {
    threshold: f64,
    min_speech_ms: f64,
    silence_end_ms: f64,
    no_speech_timeout_ms: f64,
    max_utterance_ms: f64,
    sample_rate: AtomicU32,
    sessions: Mutex<HashMap<String, MockVadSession>>,
}

impl MockMlClient {
    pub fn from_voice_config(cfg: &VoiceConfig) -> Self {
        Self {
            threshold: cfg.vad_threshold,
            min_speech_ms: cfg.vad_min_speech_ms as f64,
            silence_end_ms: cfg.vad_silence_end_ms as f64,
            no_speech_timeout_ms: cfg.vad_no_speech_timeout_sec * 1000.0,
            max_utterance_ms: cfg.vad_max_utterance_sec * 1000.0,
            sample_rate: AtomicU32::new(default_engine_sample_rate(&cfg.tts_engine)),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn score_rms(frame: &[u8]) -> f64 {
        let mut sum_sq = 0.0f64;
        let mut count = 0usize;
        for &chunk in frame.as_chunks::<2>().0 {
            let s = i16::from_le_bytes(chunk) as f64 / 32768.0;
            sum_sq += s * s;
            count += 1;
        }
        if count == 0 {
            return 0.0;
        }
        ((sum_sq / count as f64).sqrt() / 0.03).min(1.0)
    }
}

#[async_trait]
impl MlBackend for MockMlClient {
    async fn healthz(&self) -> Result<bool> {
        Ok(true)
    }

    async fn readyz(&self) -> Result<MlReadyzResponse> {
        Ok(MlReadyzResponse {
            ready: true,
            status: "ok".to_string(),
            vad: MlVadHealth {
                backend: "silero_onnx".to_string(),
                ready: true,
                detail: "mock".to_string(),
            },
            stt: MlSttHealth {
                engine: "mock_stt".to_string(),
                model: "mock".to_string(),
                available: true,
                detail: "mock".to_string(),
            },
            tts: MlTtsHealth {
                engine: "mock_tts".to_string(),
                speaker: "mock".to_string(),
                sample_rate: self.sample_rate.load(Ordering::Relaxed),
                available: true,
                detail: "mock".to_string(),
            },
        })
    }

    async fn vad_reset(&self, session_id: &str) -> Result<()> {
        self.vad_reset_with_options(session_id, VadResetOptions::default())
            .await
    }

    async fn vad_reset_with_options(
        &self,
        session_id: &str,
        _opts: VadResetOptions,
    ) -> Result<()> {
        let mut map = self.sessions.lock().unwrap();
        map.insert(session_id.to_string(), MockVadSession::default());
        Ok(())
    }

    async fn vad_frame(&self, session_id: &str, pcm16: &[u8]) -> Result<VadDecision> {
        const FRAME_BYTES: usize = 1024;
        const FRAME_MS: f64 = 32.0;

        let mut map = self.sessions.lock().unwrap();
        let sess = map.entry(session_id.to_string()).or_default();
        if sess.finalized {
            return Ok(VadDecision {
                state: VadState::SpeechEnded,
                speech_prob: 0.0,
                should_finalize: true,
                reason: "already_finalized".to_string(),
            });
        }
        sess.pending.extend_from_slice(pcm16);
        if sess.pending.len() < FRAME_BYTES {
            return Ok(VadDecision {
                state: if sess.speech_started {
                    VadState::Speaking
                } else {
                    VadState::WaitingSpeech
                },
                speech_prob: 0.0,
                should_finalize: false,
                reason: String::new(),
            });
        }

        let mut offset = 0usize;
        let mut last = VadDecision {
            state: VadState::WaitingSpeech,
            speech_prob: 0.0,
            should_finalize: false,
            reason: String::new(),
        };
        while sess.pending.len() - offset >= FRAME_BYTES {
            let chunk = &sess.pending[offset..offset + FRAME_BYTES];
            offset += FRAME_BYTES;
            sess.elapsed_ms += FRAME_MS;
            let prob = Self::score_rms(chunk);
            let is_speech = prob >= self.threshold;

            if !sess.speech_started {
                if is_speech {
                    sess.speech_accum_ms += FRAME_MS;
                    if sess.speech_accum_ms >= self.min_speech_ms {
                        sess.speech_started = true;
                        sess.silence_accum_ms = 0.0;
                        last = VadDecision {
                            state: VadState::Speaking,
                            speech_prob: prob,
                            should_finalize: false,
                            reason: String::new(),
                        };
                        continue;
                    }
                } else {
                    sess.speech_accum_ms = 0.0;
                }
                if sess.elapsed_ms >= self.no_speech_timeout_ms {
                    sess.finalized = true;
                    sess.pending.clear();
                    return Ok(VadDecision {
                        state: VadState::NoSpeechTimeout,
                        speech_prob: prob,
                        should_finalize: true,
                        reason: "no_speech_timeout".to_string(),
                    });
                }
                last = VadDecision {
                    state: VadState::WaitingSpeech,
                    speech_prob: prob,
                    should_finalize: false,
                    reason: String::new(),
                };
            } else {
                if is_speech {
                    sess.silence_accum_ms = 0.0;
                } else {
                    sess.silence_accum_ms += FRAME_MS;
                }
                if sess.silence_accum_ms >= self.silence_end_ms {
                    sess.finalized = true;
                    sess.pending.clear();
                    return Ok(VadDecision {
                        state: VadState::SpeechEnded,
                        speech_prob: prob,
                        should_finalize: true,
                        reason: "silence_end".to_string(),
                    });
                }
                if sess.elapsed_ms >= self.max_utterance_ms {
                    sess.finalized = true;
                    sess.pending.clear();
                    return Ok(VadDecision {
                        state: VadState::MaxDurationReached,
                        speech_prob: prob,
                        should_finalize: true,
                        reason: "max_utterance_limit".to_string(),
                    });
                }
                last = VadDecision {
                    state: VadState::Speaking,
                    speech_prob: prob,
                    should_finalize: false,
                    reason: String::new(),
                };
            }
        }
        sess.pending.drain(..offset);
        Ok(last)
    }

    async fn stt_transcribe(&self, _pcm16: &[u8], _sample_rate: u32) -> Result<SttResult> {
        Ok(SttResult {
            text: "тестовый запрос".to_string(),
            engine: "mock_stt".to_string(),
            latency_ms: 15.0,
            language: "ru".to_string(),
        })
    }

    async fn tts_synthesize(&self, text: &str) -> Result<TtsAudio> {
        let sr = self.sample_rate.load(Ordering::Relaxed);
        let samples = ((sr as f64) * 0.05) as usize;
        let pcm16 = vec![0u8; samples * 2 + (text.len().min(64) * 2)];
        Ok(TtsAudio {
            pcm16,
            sample_rate: sr,
            engine: "mock_tts".to_string(),
            latency_ms: 10.0,
        })
    }

    fn tts_sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Relaxed)
    }

    async fn reload_config(
        &self,
        settings: &VoiceLocalSettings,
    ) -> Result<MlConfigReloadResponse> {
        let stt_engine = if settings.stt.engine == "gigaam_onnx"
            && !settings.stt.quantization.is_empty()
            && settings.stt.quantization != "none"
        {
            format!(
                "{}:{}:{}",
                settings.stt.engine, settings.stt.model, settings.stt.quantization
            )
        } else {
            format!("{}:{}", settings.stt.engine, settings.stt.model)
        };
        let (tts_engine, speaker, detail) = if settings.tts.engine == "supertonic" {
            (
                format!("supertonic:{}", settings.tts.voice),
                settings.tts.voice.clone(),
                format!(
                    "ready (voice={}, steps={}, speed={:.2})",
                    settings.tts.voice, settings.tts.steps, settings.tts.speed
                ),
            )
        } else {
            (
                format!("{}:{}", settings.tts.engine, settings.tts.speaker),
                settings.tts.speaker.clone(),
                "mock".to_string(),
            )
        };
        let sample_rate = default_engine_sample_rate(&settings.tts.engine);
        self.sample_rate.store(sample_rate, Ordering::Relaxed);
        Ok(MlConfigReloadResponse {
            ok: true,
            stt: MlSttHealth {
                engine: stt_engine,
                model: settings.stt.model.clone(),
                available: true,
                detail: "mock".to_string(),
            },
            tts: MlTtsHealth {
                engine: tts_engine,
                speaker,
                sample_rate,
                available: true,
                detail,
            },
        })
    }
}
