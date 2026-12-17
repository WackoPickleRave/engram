use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

pub const MAX_LOUDNESS_LEVELING: u8 = 100;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomCorrectionBand {
    pub index: usize,
    pub filter_type: String,
    pub min_freq_hz: f64,
    pub max_freq_hz: f64,
    pub freq_hz: f64,
    pub bandwidth_hz: f64,
    pub q: f64,
    pub raw_gain_db: f64,
    pub gain_db: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomCorrectionStatus {
    pub available: bool,
    pub calibrated: bool,
    pub enabled: bool,
    pub calibrating: bool,
    pub calibrated_at: Option<String>,
    pub preamp_db: f64,
    pub bands: Vec<RoomCorrectionBand>,
    #[serde(default)]
    pub loudness_leveling: u8,
    pub last_error: Option<String>,
    pub camilladsp_state: Option<String>,
}

impl RoomCorrectionStatus {
    pub fn unavailable(calibrating: bool, last_error: Option<String>) -> Self {
        Self {
            available: false,
            calibrated: false,
            enabled: false,
            calibrating,
            calibrated_at: None,
            preamp_db: 0.0,
            bands: Vec::new(),
            loudness_leveling: 0,
            last_error,
            camilladsp_state: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ToggleRoomCorrectionRequest {
    pub enabled: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SetLoudnessLevelingRequest {
    pub leveling: u8,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct DuckingBypassRequest {
    active: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum RoomCorrectionError {
    #[error("station room correction is not configured (STATION_ROOM_CORRECTION_URL is empty)")]
    Unconfigured,
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    NotCalibrated(String),
    #[error("{0}")]
    InvalidArgument(String),
    #[error("{0}")]
    Timeout(String),
    #[error("{0}")]
    Upstream(String),
}

#[async_trait]
pub trait RoomCorrectionBackend: Send + Sync {
    async fn status(&self) -> Result<RoomCorrectionStatus, RoomCorrectionError>;
    async fn toggle(&self, enabled: bool) -> Result<RoomCorrectionStatus, RoomCorrectionError>;
    async fn set_leveling(&self, leveling: u8) -> Result<RoomCorrectionStatus, RoomCorrectionError>;
    async fn set_ducking_bypass(&self, _active: bool) -> Result<(), RoomCorrectionError> {
        Ok(())
    }
    async fn calibrate(&self) -> Result<RoomCorrectionStatus, RoomCorrectionError>;
}

pub struct HttpRoomCorrectionClient {
    base_url: String,
    short_client: reqwest::Client,
    duck_client: reqwest::Client,
    cal_client: reqwest::Client,
}

impl HttpRoomCorrectionClient {
    pub fn new(base_url: impl Into<String>, calibrate_timeout_secs: u64) -> Self {
        let short_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let duck_client = reqwest::Client::builder()
            .timeout(Duration::from_millis(600))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let cal_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(calibrate_timeout_secs.max(10)))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            short_client,
            duck_client,
            cal_client,
        }
    }

    async fn parse_response(resp: reqwest::Response) -> Result<RoomCorrectionStatus, RoomCorrectionError> {
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| RoomCorrectionError::Upstream(format!("failed reading station response: {e}")))?;
        if status.is_success() {
            return serde_json::from_str::<RoomCorrectionStatus>(&text).map_err(|e| {
                RoomCorrectionError::Upstream(format!("invalid JSON from station: {e}"))
            });
        }
        let msg = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(|s| s.to_string()))
            .unwrap_or_else(|| format!("station returned HTTP {status}"));
        match status.as_u16() {
            409 => Err(RoomCorrectionError::Conflict(msg)),
            400 => Err(RoomCorrectionError::NotCalibrated(msg)),
            504 => Err(RoomCorrectionError::Timeout(msg)),
            _ => Err(RoomCorrectionError::Upstream(msg)),
        }
    }
}

#[async_trait]
impl RoomCorrectionBackend for HttpRoomCorrectionClient {
    async fn status(&self) -> Result<RoomCorrectionStatus, RoomCorrectionError> {
        let url = format!("{}/status", self.base_url);
        let resp = self.short_client.get(&url).send().await.map_err(|e| {
            if e.is_timeout() {
                RoomCorrectionError::Timeout(format!("station status request timed out: {e}"))
            } else {
                RoomCorrectionError::Upstream(format!("station unreachable: {e}"))
            }
        })?;
        Self::parse_response(resp).await
    }

    async fn toggle(&self, enabled: bool) -> Result<RoomCorrectionStatus, RoomCorrectionError> {
        let url = format!("{}/toggle", self.base_url);
        let resp = self
            .short_client
            .post(&url)
            .json(&ToggleRoomCorrectionRequest { enabled })
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    RoomCorrectionError::Timeout(format!("station toggle timed out: {e}"))
                } else {
                    RoomCorrectionError::Upstream(format!("station unreachable: {e}"))
                }
            })?;
        Self::parse_response(resp).await
    }

    async fn set_leveling(&self, leveling: u8) -> Result<RoomCorrectionStatus, RoomCorrectionError> {
        let url = format!("{}/leveling", self.base_url);
        let resp = self
            .short_client
            .post(&url)
            .json(&SetLoudnessLevelingRequest { leveling })
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    RoomCorrectionError::Timeout(format!("station leveling timed out: {e}"))
                } else {
                    RoomCorrectionError::Upstream(format!("station unreachable: {e}"))
                }
            })?;
        Self::parse_response(resp).await
    }

    async fn set_ducking_bypass(&self, active: bool) -> Result<(), RoomCorrectionError> {
        let url = format!("{}/duck", self.base_url);
        let resp = self
            .duck_client
            .post(&url)
            .json(&DuckingBypassRequest { active })
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    RoomCorrectionError::Timeout(format!("station ducking bypass timed out: {e}"))
                } else {
                    RoomCorrectionError::Upstream(format!("station unreachable: {e}"))
                }
            })?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(RoomCorrectionError::Upstream(format!(
                "station /duck returned HTTP {}",
                resp.status()
            )))
        }
    }

    async fn calibrate(&self) -> Result<RoomCorrectionStatus, RoomCorrectionError> {
        let url = format!("{}/calibrate", self.base_url);
        let resp = self.cal_client.post(&url).send().await.map_err(|e| {
            if e.is_timeout() {
                RoomCorrectionError::Timeout(format!("calibration timed out: {e}"))
            } else {
                RoomCorrectionError::Upstream(format!("station unreachable during calibration: {e}"))
            }
        })?;
        Self::parse_response(resp).await
    }
}

pub struct RoomCorrectionService {
    backend: Option<Arc<dyn RoomCorrectionBackend>>,
    calibrating: Arc<AtomicBool>,
    cached_leveling: Arc<AtomicU8>,
    ducking_bypass_sent: Arc<AtomicBool>,
    last_error: RwLock<Option<String>>,
}

struct CalibratingResetGuard(Arc<AtomicBool>);

impl Drop for CalibratingResetGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl RoomCorrectionService {
    pub fn from_config(url: &str, timeout_secs: u64) -> Self {
        let trimmed = url.trim();
        let backend: Option<Arc<dyn RoomCorrectionBackend>> = if trimmed.is_empty() {
            None
        } else {
            Some(Arc::new(HttpRoomCorrectionClient::new(trimmed, timeout_secs)))
        };
        Self::with_backend(backend)
    }

    pub fn with_backend(backend: Option<Arc<dyn RoomCorrectionBackend>>) -> Self {
        Self {
            backend,
            calibrating: Arc::new(AtomicBool::new(false)),
            cached_leveling: Arc::new(AtomicU8::new(0)),
            ducking_bypass_sent: Arc::new(AtomicBool::new(false)),
            last_error: RwLock::new(None),
        }
    }

    pub fn cached_leveling(&self) -> u8 {
        self.cached_leveling.load(Ordering::Relaxed)
    }

    /// Prime `cached_leveling` asynchronously on startup so ducking bypass works even before
    /// anyone opens the System UI.
    pub fn refresh_cache_in_background(self: &Arc<Self>) {
        if self.backend.is_none() {
            return;
        }
        let svc = Arc::clone(self);
        tokio::spawn(async move {
            let _ = svc.get_status().await;
        });
    }

    /// Non-blocking ducking notification from MediaClient (Station 2 `PulsarNative` ducking only).
    /// When `loudness_leveling == 0`, this is a zero-cost atomic check with no network I/O.
    pub fn notify_ducking(&self, active: bool) {
        let Some(ref backend) = self.backend else {
            return;
        };
        if active {
            if self.calibrating.load(Ordering::SeqCst)
                || self.cached_leveling.load(Ordering::Relaxed) == 0
            {
                return;
            }
            if self
                .ducking_bypass_sent
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return;
            }
            let backend = Arc::clone(backend);
            let sent_flag = Arc::clone(&self.ducking_bypass_sent);
            tokio::spawn(async move {
                if let Err(err) = backend.set_ducking_bypass(true).await {
                    sent_flag.store(false, Ordering::SeqCst);
                    tracing::debug!("station leveling ducking bypass (active=true) failed: {err}");
                }
            });
        } else if self.ducking_bypass_sent.swap(false, Ordering::SeqCst) {
            let backend = Arc::clone(backend);
            tokio::spawn(async move {
                if let Err(err) = backend.set_ducking_bypass(false).await {
                    tracing::debug!("station leveling ducking bypass (active=false) failed: {err}");
                }
            });
        }
    }

    pub async fn get_status(&self) -> RoomCorrectionStatus {
        let local_cal = self.calibrating.load(Ordering::SeqCst);
        let Some(ref backend) = self.backend else {
            return RoomCorrectionStatus::unavailable(local_cal, None);
        };
        match backend.status().await {
            Ok(mut st) => {
                self.cached_leveling
                    .store(st.loudness_leveling.min(MAX_LOUDNESS_LEVELING), Ordering::Relaxed);
                st.calibrating = st.calibrating || local_cal;
                if st.last_error.is_none() {
                    st.last_error = self.last_error.read().await.clone();
                }
                st
            }
            Err(e) => {
                RoomCorrectionStatus::unavailable(local_cal, Some(e.to_string()))
            }
        }
    }

    pub async fn toggle(&self, enabled: bool) -> Result<RoomCorrectionStatus, RoomCorrectionError> {
        let Some(ref backend) = self.backend else {
            return Err(RoomCorrectionError::Unconfigured);
        };
        if self.calibrating.load(Ordering::SeqCst) {
            return Err(RoomCorrectionError::Conflict(
                "calibration is currently in progress".to_string(),
            ));
        }
        match backend.toggle(enabled).await {
            Ok(st) => {
                self.cached_leveling
                    .store(st.loudness_leveling.min(MAX_LOUDNESS_LEVELING), Ordering::Relaxed);
                self.ducking_bypass_sent.store(false, Ordering::SeqCst);
                *self.last_error.write().await = None;
                Ok(st)
            }
            Err(e) => {
                *self.last_error.write().await = Some(e.to_string());
                Err(e)
            }
        }
    }

    pub async fn set_leveling(
        &self,
        leveling: u8,
    ) -> Result<RoomCorrectionStatus, RoomCorrectionError> {
        let Some(ref backend) = self.backend else {
            return Err(RoomCorrectionError::Unconfigured);
        };
        if leveling > MAX_LOUDNESS_LEVELING {
            return Err(RoomCorrectionError::InvalidArgument(format!(
                "leveling must be between 0 and {MAX_LOUDNESS_LEVELING}"
            )));
        }
        if self.calibrating.load(Ordering::SeqCst) {
            return Err(RoomCorrectionError::Conflict(
                "calibration is currently in progress".to_string(),
            ));
        }
        match backend.set_leveling(leveling).await {
            Ok(st) => {
                self.cached_leveling
                    .store(st.loudness_leveling.min(MAX_LOUDNESS_LEVELING), Ordering::Relaxed);
                self.ducking_bypass_sent.store(false, Ordering::SeqCst);
                *self.last_error.write().await = None;
                Ok(st)
            }
            Err(e) => {
                *self.last_error.write().await = Some(e.to_string());
                Err(e)
            }
        }
    }

    pub async fn calibrate(&self) -> Result<RoomCorrectionStatus, RoomCorrectionError> {
        let Some(ref backend) = self.backend else {
            return Err(RoomCorrectionError::Unconfigured);
        };
        if self
            .calibrating
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(RoomCorrectionError::Conflict(
                "calibration is already in progress".to_string(),
            ));
        }
        let _guard = CalibratingResetGuard(Arc::clone(&self.calibrating));
        self.ducking_bypass_sent.store(false, Ordering::SeqCst);
        match backend.calibrate().await {
            Ok(st) => {
                self.cached_leveling
                    .store(st.loudness_leveling.min(MAX_LOUDNESS_LEVELING), Ordering::Relaxed);
                *self.last_error.write().await = None;
                Ok(st)
            }
            Err(e) => {
                *self.last_error.write().await = Some(e.to_string());
                Err(e)
            }
        }
    }
}
