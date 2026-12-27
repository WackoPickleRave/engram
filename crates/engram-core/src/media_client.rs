use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use chrono::Utc;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::config::MediaConfig;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct MaAuthFile {
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MaAuthBackoff {
    None,
    LoginRequired(String),
    SetupTimeout(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaConnectError {
    InvalidInput(String),
    InvalidCredentials(String),
    UpstreamUnavailable(String),
    Internal(String),
}

impl std::fmt::Display for MaConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidInput(msg)
            | Self::InvalidCredentials(msg)
            | Self::UpstreamUnavailable(msg)
            | Self::Internal(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for MaConnectError {}

#[derive(Debug, Clone, Default)]
pub struct NowPlayingInfo {
    pub connected: bool,
    pub state: String,
    pub source: String,
    pub title: String,
    pub artist: String,
    pub volume: Option<i32>,
    pub player_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DuckingMode {
    None,
    PulsarNative,  // Station 2 Sendspin (MA or browser-on-station): Pulsar ducks to 0.15 natively
    BrowserBridge, // Cast TV (audio_output=cast): bridge /session/duck
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BridgeDuckOutcome {
    Ducked,
    NotDucked,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserIdleAction {
    None,
    StoppedIdleStream,
    ReconnectedOnActivity,
}

#[derive(Debug, Default)]
struct BrowserIdleStopState {
    idle_since: Option<Instant>,
    auto_reconnect_armed: bool,
}

pub struct MediaClient {
    ma_url: String,
    manual_token: Option<String>,
    auth_file: PathBuf,
    player_name: String,
    bridge_url: String,
    bridge_stream_url: String,
    sendspin_preferred_format: String,
    browser_audio_idle_stop_sec: u64,
    media_settings_file: PathBuf,
    default_playback_mode: crate::config::MediaPlaybackMode,
    duck_volume: std::sync::atomic::AtomicU8,
    radio_fixed_gain_db: Mutex<f64>,
    client: Client,
    cached_player_id: Mutex<Option<String>>,
    ducking_target: Mutex<DuckingMode>,
    duck_mutex: tokio::sync::Mutex<()>,
    ducking_epoch: std::sync::atomic::AtomicU64,
    paused_by_station: std::sync::atomic::AtomicBool,
    last_internal_ma_stop_at: Mutex<Option<Instant>>,
    auth_cache: tokio::sync::RwLock<Option<MaAuthFile>>,
    auth_backoff: Mutex<MaAuthBackoff>,
    auth_mutex: tokio::sync::Mutex<()>,
    providers_ensured: tokio::sync::Mutex<bool>,
    sendspin_format_ensured: tokio::sync::Mutex<bool>,
    browser_idle_state: Mutex<BrowserIdleStopState>,
    room_correction: Mutex<Option<std::sync::Arc<crate::room_correction::RoomCorrectionService>>>,
}

impl MediaClient {
    pub fn new(cfg: &MediaConfig) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?;
        let manual = cfg.music_assistant_token.expose().trim().to_string();
        let manual_token = if manual.is_empty() { None } else { Some(manual) };
        let initial_cache = Self::load_auth_file_sync(&cfg.music_assistant_auth_file);
        let bridge_url = cfg.browser_bridge_url.trim_end_matches('/').to_string();
        let bridge_stream_url = if cfg.browser_bridge_stream_url.trim().is_empty() {
            format!("{bridge_url}/stream.flac")
        } else {
            cfg.browser_bridge_stream_url.trim().to_string()
        };
        Ok(Self {
            ma_url: cfg.music_assistant_url.trim_end_matches('/').to_string(),
            manual_token,
            auth_file: cfg.music_assistant_auth_file.clone(),
            player_name: cfg.music_assistant_player_name.clone(),
            bridge_url,
            bridge_stream_url,
            sendspin_preferred_format: cfg.sendspin_preferred_format.trim().to_string(),
            browser_audio_idle_stop_sec: cfg.browser_audio_idle_stop_sec,
            media_settings_file: cfg.media_settings_file.clone(),
            default_playback_mode: cfg.default_playback_mode,
            duck_volume: std::sync::atomic::AtomicU8::new(cfg.duck_volume_level.clamp(5, 80)),
            radio_fixed_gain_db: Mutex::new(crate::config::sanitize_media_radio_fixed_gain_db(
                cfg.radio_fixed_gain_db,
            )),
            client,
            cached_player_id: Mutex::new(None),
            ducking_target: Mutex::new(DuckingMode::None),
            duck_mutex: tokio::sync::Mutex::new(()),
            ducking_epoch: std::sync::atomic::AtomicU64::new(0),
            paused_by_station: std::sync::atomic::AtomicBool::new(false),
            last_internal_ma_stop_at: Mutex::new(None),
            auth_cache: tokio::sync::RwLock::new(initial_cache),
            auth_backoff: Mutex::new(MaAuthBackoff::None),
            auth_mutex: tokio::sync::Mutex::new(()),
            providers_ensured: tokio::sync::Mutex::new(false),
            sendspin_format_ensured: tokio::sync::Mutex::new(false),
            browser_idle_state: Mutex::new(BrowserIdleStopState::default()),
            room_correction: Mutex::new(None),
        })
    }

    pub fn set_room_correction(
        &self,
        rc: std::sync::Arc<crate::room_correction::RoomCorrectionService>,
    ) {
        *self.room_correction.lock().unwrap() = Some(rc);
    }

    fn load_auth_file_sync(path: &PathBuf) -> Option<MaAuthFile> {
        let content = fs::read_to_string(path).ok()?;
        serde_json::from_str::<MaAuthFile>(&content).ok()
    }

    fn save_auth_file_sync(&self, auth: &MaAuthFile) -> Result<()> {
        if let Some(parent) = self.auth_file.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let parent = self
            .auth_file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        let file_name = self
            .auth_file
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("ma_auth.json");
        let tmp_path = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4().simple()));

        let payload = serde_json::to_vec_pretty(auth)?;
        let write_res = (|| -> std::io::Result<()> {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            opts.mode(0o600);

            let mut f = opts.open(&tmp_path)?;
            f.write_all(&payload)?;
            f.write_all(b"\n")?;
            f.sync_all()?;

            #[cfg(unix)]
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;

            fs::rename(&tmp_path, &self.auth_file)?;
            Ok(())
        })();

        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err.into());
        }
        Ok(())
    }

    async fn current_cached_token(&self) -> Option<String> {
        if let Some(ref manual) = self.manual_token {
            return Some(manual.clone());
        }
        let guard = self.auth_cache.read().await;
        guard
            .as_ref()
            .map(|a| a.token.trim().to_string())
            .filter(|t| !t.is_empty())
    }

    async fn login_request(&self, username: &str, password: &str) -> Result<Result<String, StatusCode>> {
        let resp = self
            .client
            .post(format!("{}/auth/login", self.ma_url))
            .json(&json!({
                "provider_id": "builtin",
                "credentials": {
                    "username": username,
                    "password": password,
                },
                "device_name": "ENGRAM Core",
            }))
            .send()
            .await?;

        let status = resp.status();
        if status.is_success() {
            let data: Value = resp.json().await?;
            let token = data
                .get("token")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("Music Assistant /auth/login succeeded without token"))?;
            Ok(Ok(token))
        } else {
            Ok(Err(status))
        }
    }

    async fn setup_request(&self, username: &str, password: &str) -> Result<Result<String, StatusCode>> {
        let resp = self
            .client
            .post(format!("{}/setup", self.ma_url))
            .json(&json!({
                "username": username,
                "password": password,
                "device_name": "ENGRAM Core",
            }))
            .send()
            .await?;

        let status = resp.status();
        if status.is_success() {
            let data: Value = resp.json().await?;
            let token = data
                .get("token")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("Music Assistant /setup succeeded without token"))?;
            Ok(Ok(token))
        } else {
            Ok(Err(status))
        }
    }

    async fn complete_onboarding_best_effort(&self, token: &str) {
        let res = self
            .client
            .post(format!("{}/api", self.ma_url))
            .bearer_auth(token)
            .json(&json!({
                "message_id": &Uuid::new_v4().simple().to_string()[..10],
                "command": "config/onboard_complete",
                "args": {},
            }))
            .send()
            .await;
        match res {
            Ok(resp) if resp.status().is_success() => {
                debug!("Music Assistant config/onboard_complete succeeded");
            }
            Ok(resp) => {
                warn!(
                    "Music Assistant config/onboard_complete returned HTTP {} (continuing)",
                    resp.status().as_u16()
                );
            }
            Err(err) => {
                warn!("Music Assistant config/onboard_complete failed (continuing): {err}");
            }
        }
    }

    pub async fn ensure_authenticated(&self, force_refresh: bool) -> Result<String> {
        if let Some(ref manual) = self.manual_token {
            return Ok(manual.clone());
        }

        let _guard = self.auth_mutex.lock().await;

        let mut cached = self.auth_cache.read().await.clone();
        if cached.is_none() {
            if let Some(loaded) = Self::load_auth_file_sync(&self.auth_file) {
                *self.auth_cache.write().await = Some(loaded.clone());
                cached = Some(loaded);
            }
        }

        if !force_refresh {
            if let Some(ref auth) = cached {
                let tok = auth.token.trim();
                if !tok.is_empty() {
                    return Ok(tok.to_string());
                }
            }
        }

        if let MaAuthBackoff::LoginRequired(ref reason) = *self.auth_backoff.lock().unwrap() {
            return Err(anyhow!("Music Assistant {reason}"));
        }

        let mut try_setup = true;
        if let Some(ref auth) = cached {
            if !auth.username.trim().is_empty() && !auth.password.is_empty() {
                match self.login_request(&auth.username, &auth.password).await? {
                    Ok(fresh_token) => {
                        let updated = MaAuthFile {
                            username: auth.username.clone(),
                            password: auth.password.clone(),
                            token: fresh_token.clone(),
                            updated_at: Utc::now().to_rfc3339(),
                        };
                        self.save_auth_file_sync(&updated)?;
                        *self.auth_cache.write().await = Some(updated);
                        *self.auth_backoff.lock().unwrap() = MaAuthBackoff::None;
                        info!("Refreshed Music Assistant token via /auth/login");
                        return Ok(fresh_token);
                    }
                    Err(StatusCode::UNAUTHORIZED) => {
                        let msg = "login required (stored credentials rejected)".to_string();
                        *self.auth_backoff.lock().unwrap() =
                            MaAuthBackoff::LoginRequired(msg.clone());
                        return Err(anyhow!("Music Assistant {msg}"));
                    }
                    Err(StatusCode::FORBIDDEN) => {
                        // MA database may have been reset ("Setup required"); fall through to auto-setup.
                        info!("Music Assistant /auth/login returned 403; attempting auto-setup");
                        try_setup = true;
                    }
                    Err(status) => {
                        return Err(anyhow!(
                            "Music Assistant /auth/login failed (HTTP {})",
                            status.as_u16()
                        ));
                    }
                }
            }
        }

        if !try_setup {
            return Err(anyhow!("Music Assistant authentication unavailable"));
        }

        // Generate a cryptographically secure random password (32 alphanumeric chars from OS CSPRNG).
        let password = Uuid::new_v4().simple().to_string();
        let username = "engram";

        match self.setup_request(username, &password).await? {
            Ok(token) => {
                let saved = MaAuthFile {
                    username: username.to_string(),
                    password,
                    token: token.clone(),
                    updated_at: Utc::now().to_rfc3339(),
                };
                self.save_auth_file_sync(&saved)?;
                *self.auth_cache.write().await = Some(saved);
                *self.auth_backoff.lock().unwrap() = MaAuthBackoff::None;
                drop(_guard);
                *self.providers_ensured.lock().await = false;
                *self.sendspin_format_ensured.lock().await = false;
                self.complete_onboarding_best_effort(&token).await;
                info!("Auto-bootstrapped Music Assistant account and saved credentials");
                Ok(token)
            }
            Err(StatusCode::BAD_REQUEST) => {
                let msg = "login required (setup already completed)".to_string();
                *self.auth_backoff.lock().unwrap() = MaAuthBackoff::LoginRequired(msg.clone());
                Err(anyhow!("Music Assistant {msg}"))
            }
            Err(StatusCode::FORBIDDEN) => {
                let msg = "setup window expired — restart music-assistant".to_string();
                *self.auth_backoff.lock().unwrap() = MaAuthBackoff::SetupTimeout(msg.clone());
                Err(anyhow!("Music Assistant {msg}"))
            }
            Err(status) => Err(anyhow!(
                "Music Assistant /setup failed (HTTP {})",
                status.as_u16()
            )),
        }
    }

    pub async fn connect_with_credentials(
        &self,
        username: &str,
        password: &str,
    ) -> std::result::Result<(), MaConnectError> {
        let user = username.trim();
        if user.is_empty() || password.is_empty() {
            return Err(MaConnectError::InvalidInput(
                "Username and password are required".to_string(),
            ));
        }

        let _guard = self.auth_mutex.lock().await;
        match self
            .login_request(user, password)
            .await
            .map_err(|err| MaConnectError::UpstreamUnavailable(err.to_string()))?
        {
            Ok(token) => {
                let saved = MaAuthFile {
                    username: user.to_string(),
                    password: password.to_string(),
                    token,
                    updated_at: Utc::now().to_rfc3339(),
                };
                self.save_auth_file_sync(&saved)
                    .map_err(|err| MaConnectError::Internal(err.to_string()))?;
                *self.auth_cache.write().await = Some(saved);
                *self.auth_backoff.lock().unwrap() = MaAuthBackoff::None;
                *self.cached_player_id.lock().unwrap() = None;
                // Release auth_mutex before locking ensured flags to avoid AB-BA deadlock
                // with ensure_station_and_default_providers -> ma_command -> ensure_authenticated.
                drop(_guard);
                *self.providers_ensured.lock().await = false;
                *self.sendspin_format_ensured.lock().await = false;
                info!("Connected Music Assistant using provided credentials");
                Ok(())
            }
            Err(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => Err(
                MaConnectError::InvalidCredentials("Invalid Music Assistant credentials".to_string()),
            ),
            Err(status) => Err(MaConnectError::UpstreamUnavailable(format!(
                "Music Assistant login failed (HTTP {})",
                status.as_u16()
            ))),
        }
    }

    async fn send_ma_api(
        &self,
        command: &str,
        args: &Value,
        token: &str,
        timeout: Option<Duration>,
    ) -> Result<reqwest::Response> {
        let mut req = self
            .client
            .post(format!("{}/api", self.ma_url))
            .json(&json!({
                "message_id": &Uuid::new_v4().simple().to_string()[..10],
                "command": command,
                "args": args,
            }));
        if let Some(dur) = timeout {
            req = req.timeout(dur);
        }
        if !token.is_empty() {
            req = req.bearer_auth(token);
        }
        Ok(req.send().await?)
    }

    async fn ma_command(&self, command: &str, args: Value) -> Result<Value> {
        self.ma_command_with_timeout(command, args, None).await
    }

    async fn ma_command_with_timeout(
        &self,
        command: &str,
        args: Value,
        timeout: Option<Duration>,
    ) -> Result<Value> {
        let token = match self.current_cached_token().await {
            Some(tok) => tok,
            None => self.ensure_authenticated(false).await?,
        };

        let mut resp = self.send_ma_api(command, &args, &token, timeout).await?;
        let mut status = resp.status();

        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
            && self.manual_token.is_none()
        {
            let refreshed = self.ensure_authenticated(true).await?;
            resp = self.send_ma_api(command, &args, &refreshed, timeout).await?;
            status = resp.status();
        }

        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "Music Assistant HTTP {status}: {}",
                &body[..body.len().min(200)]
            ));
        }
        let data: Value = resp.json().await?;
        if let Some(code) = data.get("error_code") {
            let details = data.get("details").and_then(|v| v.as_str()).unwrap_or("");
            return Err(anyhow!("Music Assistant error {code}: {details}"));
        }
        Ok(data.get("result").cloned().unwrap_or(data))
    }

    pub async fn resolve_player_id(&self) -> Option<String> {
        if let Some(id) = self.cached_player_id.lock().unwrap().clone() {
            return Some(id);
        }
        let players = match self.ma_command("players/all", json!({})).await {
            Ok(Value::Array(arr)) => arr,
            Ok(_) => return None,
            Err(err) => {
                debug!("Unable to fetch Music Assistant players: {err}");
                return None;
            }
        };
        let target = self.player_name.to_lowercase();
        for p in &players {
            let name = p
                .get("display_name")
                .or_else(|| p.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            let pid = p.get("player_id").and_then(|v| v.as_str()).unwrap_or("");
            if !pid.is_empty()
                && (name.contains(&target) || name.contains("sendspin") || name.contains("station"))
            {
                *self.cached_player_id.lock().unwrap() = Some(pid.to_string());
                return Some(pid.to_string());
            }
        }
        for p in &players {
            if p.get("available").and_then(|v| v.as_bool()).unwrap_or(false) {
                if let Some(pid) = p.get("player_id").and_then(|v| v.as_str()) {
                    *self.cached_player_id.lock().unwrap() = Some(pid.to_string());
                    return Some(pid.to_string());
                }
            }
        }
        None
    }

    async fn check_auth_me(&self, token: &str) -> Result<StatusCode, reqwest::Error> {
        self.client
            .get(format!("{}/auth/me", self.ma_url))
            .bearer_auth(token)
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .map(|resp| resp.status())
    }

    pub async fn probe_music_assistant(&self) -> (bool, String) {
        let token = match self.current_cached_token().await {
            Some(tok) => tok,
            None => {
                if let MaAuthBackoff::LoginRequired(msg) = self.auth_backoff.lock().unwrap().clone() {
                    return (false, msg);
                }
                match self.ensure_authenticated(false).await {
                    Ok(tok) => tok,
                    Err(err) => {
                        return match self.auth_backoff.lock().unwrap().clone() {
                            MaAuthBackoff::LoginRequired(msg) | MaAuthBackoff::SetupTimeout(msg) => {
                                (false, msg)
                            }
                            MaAuthBackoff::None => (false, format!("unreachable ({err})")),
                        };
                    }
                }
            }
        };

        match self.check_auth_me(&token).await {
            Ok(status) if status.is_success() => {
                let mut backoff = self.auth_backoff.lock().unwrap();
                if matches!(*backoff, MaAuthBackoff::SetupTimeout(_)) {
                    *backoff = MaAuthBackoff::None;
                }
                (true, "connected".to_string())
            }
            Ok(status) if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => {
                let code = status.as_u16();
                if self.manual_token.is_some() {
                    return (false, format!("auth required (HTTP {code})"));
                }
                if let MaAuthBackoff::LoginRequired(msg) = self.auth_backoff.lock().unwrap().clone() {
                    return (false, msg);
                }
                match self.ensure_authenticated(true).await {
                    Ok(fresh) => match self.check_auth_me(&fresh).await {
                        Ok(s2) if s2.is_success() => (true, "connected".to_string()),
                        Ok(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => {
                            (false, "login required".to_string())
                        }
                        Ok(s2) => (false, format!("HTTP {}", s2.as_u16())),
                        Err(err) => (false, format!("unreachable ({err})")),
                    },
                    Err(err) => match self.auth_backoff.lock().unwrap().clone() {
                        MaAuthBackoff::LoginRequired(msg) | MaAuthBackoff::SetupTimeout(msg) => {
                            (false, msg)
                        }
                        MaAuthBackoff::None => (false, format!("auth failed ({err})")),
                    },
                }
            }
            Ok(status) => (false, format!("HTTP {}", status.as_u16())),
            Err(err) => (false, format!("unreachable ({err})")),
        }
    }

    /// Idempotently register Station 2's IP in MA's `sendspin` provider
    /// (`manual_discovery_ip_addresses`), enable the free `radiobrowser`
    /// provider, configure static `fixed_gain` normalization on live/radio streams,
    /// and configure Station 2's Sendspin preferred audio format.
    /// Failures are logged at WARN and never fail the caller.
    pub async fn ensure_station_and_default_providers(&self, station_ip: &str) {
        {
            let mut ensured = self.providers_ensured.lock().await;
            if !*ensured {
                let mut all_ok = true;
                let ip = station_ip.trim();
                if !ip.is_empty() {
                    if let Err(err) = self.ensure_sendspin_station_ip(ip).await {
                        warn!(
                            "Failed to ensure Station 2 IP ({ip}) in Music Assistant sendspin config: {err}"
                        );
                        all_ok = false;
                    }
                }

                if let Err(err) = self.ensure_radiobrowser_provider().await {
                    warn!("Failed to ensure radiobrowser provider in Music Assistant: {err}");
                    all_ok = false;
                }

                if let Err(err) = self.ensure_streams_radio_normalization_fixed_gain().await {
                    warn!(
                        "Failed to configure fixed-gain radio normalization in Music Assistant streams config: {err}"
                    );
                    all_ok = false;
                }

                if all_ok {
                    *ensured = true;
                }
            }
        }

        let mut sf_ensured = self.sendspin_format_ensured.lock().await;
        if !*sf_ensured {
            match self.ensure_sendspin_preferred_format().await {
                Ok(true) => {
                    *sf_ensured = true;
                }
                Ok(false) => {
                    // Sendspin player not connected or options not yet available; retry on next poll.
                }
                Err(err) => {
                    warn!(
                        "Failed to ensure preferred Sendspin format in Music Assistant: {err}"
                    );
                }
            }
        }
    }

    async fn ensure_streams_radio_normalization_fixed_gain(&self) -> Result<()> {
        let cfg = self
            .ma_command("config/core/get", json!({ "domain": "streams" }))
            .await?;
        let values = cfg.get("values");
        let current_mode =
            extract_config_entry_str(values.and_then(|v| v.get("volume_normalization_radio")));
        let current_gain = extract_config_entry_f64(
            values.and_then(|v| v.get("volume_normalization_fixed_gain_radio")),
        );
        let target_gain =
            crate::config::sanitize_media_radio_fixed_gain_db(self.radio_fixed_gain_db());

        match current_mode.as_deref() {
            Some(val)
                if val.eq_ignore_ascii_case("fixed_gain")
                    && current_gain.is_some_and(|g| (g - target_gain).abs() < 1e-3) =>
            {
                return Ok(());
            }
            Some(val) if val.eq_ignore_ascii_case("fixed_gain") => {}
            Some(val)
                if !val.is_empty()
                    && !val.eq_ignore_ascii_case("disabled")
                    && !val.eq_ignore_ascii_case("fallback_dynamic")
                    && !val.eq_ignore_ascii_case("dynamic") =>
            {
                debug!("Preserving custom Music Assistant volume_normalization_radio={val}");
                return Ok(());
            }
            _ => {}
        }

        let payload = build_streams_radio_normalization_payload(target_gain);
        self.ma_command("config/core/save", payload).await?;
        info!(
            "Configured Music Assistant static radio normalization (volume_normalization_radio=fixed_gain, volume_normalization_fixed_gain_radio={target_gain:.1} dB)"
        );
        Ok(())
    }

    async fn ensure_sendspin_preferred_format(&self) -> Result<bool> {
        let target = self.sendspin_preferred_format.trim();
        if target.is_empty() {
            return Ok(true);
        }

        let players = match self.ma_command("players/all", json!({})).await? {
            Value::Array(arr) => arr,
            _ => return Ok(false),
        };
        let Some(sendspin_pid) = find_station_sendspin_player_id(&players, &self.player_name) else {
            debug!(
                "No Sendspin player for '{}' found yet in Music Assistant",
                self.player_name
            );
            return Ok(false);
        };

        let cfg = self
            .ma_command("config/players/get", json!({ "player_id": sendspin_pid }))
            .await?;
        let Some(entry) = cfg
            .get("values")
            .and_then(|v| v.get("preferred_sendspin_format"))
        else {
            debug!(
                "Sendspin player {sendspin_pid} has no preferred_sendspin_format entry yet"
            );
            return Ok(false);
        };

        let current = extract_config_entry_str(Some(entry));
        if current.as_deref() == Some(target) {
            return Ok(true);
        }
        if let Some(val) = current.as_deref().filter(|s| !s.is_empty()) {
            if !val.eq_ignore_ascii_case("automatic") {
                debug!(
                    "Preserving custom preferred_sendspin_format={val} on Sendspin player {sendspin_pid}"
                );
                return Ok(true);
            }
        }

        if !config_entry_has_option(entry, target) {
            warn!(
                "Target Sendspin format '{target}' is not available in options for player {sendspin_pid}; leaving automatic"
            );
            return Ok(true);
        }

        self.ma_command(
            "config/players/save",
            json!({
                "player_id": sendspin_pid,
                "values": {
                    "preferred_sendspin_format": target,
                },
            }),
        )
        .await?;
        info!("Configured Sendspin player {sendspin_pid} preferred_sendspin_format={target}");
        Ok(true)
    }

    async fn ensure_sendspin_station_ip(&self, station_host: &str) -> Result<()> {
        let resolved_ip = resolve_station_host_to_ip(station_host).await;
        let cfg = self
            .ma_command(
                "config/providers/get",
                json!({ "instance_id": "sendspin" }),
            )
            .await?;

        let mut ips = extract_ip_list(
            cfg.get("values")
                .and_then(|v| v.get("manual_discovery_ip_addresses")),
        );

        if ips.iter().any(|existing| existing == &resolved_ip) {
            return Ok(());
        }

        ips.push(resolved_ip.clone());
        self.ma_command(
            "config/providers/save",
            json!({
                "provider_domain": "sendspin",
                "instance_id": "sendspin",
                "values": {
                    "manual_discovery_ip_addresses": ips,
                },
            }),
        )
        .await?;
        info!(
            "Registered Station 2 IP {resolved_ip} (from {station_host}) in Music Assistant sendspin manual_discovery_ip_addresses"
        );
        Ok(())
    }

    async fn ensure_radiobrowser_provider(&self) -> Result<()> {
        let providers = self.ma_command("config/providers", json!({})).await?;
        let arr = providers
            .as_array()
            .ok_or_else(|| anyhow!("unexpected config/providers response"))?;
        let has_radiobrowser = arr.iter().any(|entry| {
            entry.get("domain").and_then(|v| v.as_str()) == Some("radiobrowser")
        });
        if has_radiobrowser {
            return Ok(());
        }

        self.ma_command(
            "config/providers/setup",
            json!({
                "provider_domain": "radiobrowser",
            }),
        )
        .await?;
        info!("Enabled radiobrowser provider in Music Assistant");
        Ok(())
    }

    pub async fn probe_browser_bridge(&self) -> (bool, Value) {
        match self
            .client
            .get(format!("{}/status", self.bridge_url))
            .timeout(Duration::from_secs(3))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
                Ok(v) => (true, v),
                Err(err) => (false, json!({ "status": format!("invalid json ({err})") })),
            },
            Ok(resp) => (false, json!({ "status": format!("HTTP {}", resp.status().as_u16()) })),
            Err(err) => (false, json!({ "status": format!("unreachable ({err})") })),
        }
    }

    fn is_browser_playback_mode(&self) -> bool {
        let defaults = crate::config::MediaPlaybackSettings {
            mode: self.default_playback_mode,
            ..crate::config::MediaPlaybackSettings::default()
        };
        crate::config::load_media_playback_settings(&self.media_settings_file, defaults).mode
            == crate::config::MediaPlaybackMode::Browser
    }

    async fn ma_player_state(&self) -> String {
        let Some(pid) = self.resolve_player_id().await else {
            return "idle".to_string();
        };
        let Ok(Value::Array(players)) = self.ma_command("players/all", json!({})).await else {
            return "idle".to_string();
        };
        players
            .iter()
            .find(|p| p.get("player_id").and_then(|v| v.as_str()) == Some(pid.as_str()))
            .and_then(|p| p.get("state").and_then(|v| v.as_str()))
            .unwrap_or("idle")
            .to_string()
    }

    pub async fn now_playing(&self) -> NowPlayingInfo {
        let Some(pid) = self.resolve_player_id().await else {
            return NowPlayingInfo::default();
        };
        let Ok(Value::Array(players)) = self.ma_command("players/all", json!({})).await else {
            return NowPlayingInfo::default();
        };
        let Some(player) = players
            .iter()
            .find(|p| p.get("player_id").and_then(|v| v.as_str()) == Some(pid.as_str()))
        else {
            return NowPlayingInfo::default();
        };
        let current = player.get("current_media").cloned().unwrap_or_else(|| json!({}));
        let mut info = NowPlayingInfo {
            connected: true,
            state: player
                .get("state")
                .and_then(|v| v.as_str())
                .unwrap_or("idle")
                .to_string(),
            source: player
                .get("provider")
                .and_then(|v| v.as_str())
                .unwrap_or("sendspin")
                .to_string(),
            title: current
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            artist: current
                .get("artist")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            volume: player
                .get("volume_level")
                .and_then(|v| v.as_i64())
                .map(|v| v as i32),
            player_id: Some(pid),
        };
        let (br_ok, br_data) = self.probe_browser_bridge().await;
        let br_streaming = br_ok
            && br_data
                .get("streaming")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        let br_has_media = br_ok
            && br_data
                .get("has_media")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        let br_audio_active = if br_ok {
            br_data.get("audio_active").and_then(|v| v.as_bool())
        } else {
            None
        };
        let ma_is_browser_stream = is_ma_player_playing_browser_stream(
            player,
            &self.bridge_url,
            &self.bridge_stream_url,
        ) || (br_streaming && info.title.eq_ignore_ascii_case("stream"));

        if br_ok
            && (br_streaming || ma_is_browser_stream)
            && !br_has_media
            && br_audio_active != Some(true)
        {
            info.state = "idle".to_string();
            info.source = "none".to_string();
            info.title.clear();
            info.artist.clear();
            return info;
        }

        let ma_idle_or_paused = info.state.eq_ignore_ascii_case("idle")
            || info.state.eq_ignore_ascii_case("paused");
        let ma_empty_track = info.title.is_empty() && info.artist.is_empty();
        let use_bridge_metadata = br_streaming
            || (br_has_media
                && ma_idle_or_paused
                && (self.is_browser_playback_mode() || ma_empty_track));

        if use_bridge_metadata {
            if let Some(t) = br_data
                .get("media_title")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                info.title = t.to_string();
            }
            if let Some(a) = br_data
                .get("media_artist")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                info.artist = a.to_string();
            }
            if let Some(paused) = br_data.get("media_paused").and_then(|v| v.as_bool()) {
                info.state = if paused { "paused" } else { "playing" }.to_string();
            }
        } else if info.state.eq_ignore_ascii_case("idle")
            || info.state.eq_ignore_ascii_case("off")
        {
            info.source = "none".to_string();
            info.title.clear();
            info.artist.clear();
        }
        info
    }

    pub async fn is_browser_streaming(&self) -> bool {
        let (ok, data) = self.probe_browser_bridge().await;
        ok && data
            .get("streaming")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    /// Stops Music Assistant playback on the Station when it is currently pulling
    /// the browser-audio-bridge stream, so switching Cast `audio_output`
    /// to `"cast"` avoids duplicating browser audio on the Station without disrupting
    /// unrelated Music Assistant tracks or closing the browser page.
    pub async fn stop_browser_audio_on_station_if_active(&self) -> bool {
        self.reset_browser_idle_state();
        if !self.is_browser_streaming().await {
            return false;
        }
        let Some(pid) = self.resolve_player_id().await else {
            return false;
        };
        self.mark_internal_ma_stop();
        self.ma_command("players/cmd/stop", json!({ "player_id": pid }))
            .await
            .is_ok()
    }

    pub fn reset_browser_idle_state(&self) {
        let mut st = self.browser_idle_state.lock().unwrap();
        st.idle_since = None;
        st.auto_reconnect_armed = false;
    }

    /// Evaluate whether an open browser audio stream has been silent/idle longer than
    /// `BROWSER_AUDIO_IDLE_STOP_SEC` (while not ducking), and if so stop only the
    /// Music Assistant stream while preserving the browser tab.
    ///
    /// If the stream was previously stopped by idle-stop and the user later clicks
    /// Play manually in the browser (e.g. via noVNC), automatically reconnects MA to
    /// `bridge_stream_url` as long as MA is not playing unrelated media and Cast is
    /// not routing audio solely to a TV.
    pub async fn evaluate_browser_idle_stop(&self, br_ok: bool, br_data: &Value) -> BrowserIdleAction {
        self.evaluate_browser_idle_stop_at(br_ok, br_data, Instant::now())
            .await
    }

    pub async fn evaluate_browser_idle_stop_at(
        &self,
        br_ok: bool,
        br_data: &Value,
        now: Instant,
    ) -> BrowserIdleAction {
        if self.browser_audio_idle_stop_sec == 0 {
            self.reset_browser_idle_state();
            return BrowserIdleAction::None;
        }
        if !br_ok {
            self.browser_idle_state.lock().unwrap().idle_since = None;
            return BrowserIdleAction::None;
        }

        let streaming = br_data
            .get("streaming")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let has_media = br_data
            .get("has_media")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let media_paused = br_data.get("media_paused").and_then(|v| v.as_bool());
        let active_url = br_data
            .get("active_url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let pulse_active_sink_inputs = br_data
            .get("pulse_active_sink_inputs")
            .and_then(|v| v.as_u64());
        let audio_active_field = br_data.get("audio_active").and_then(|v| v.as_bool());
        let cast_active = br_data
            .get("cast_active")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let cast_only_audio = cast_active
            && br_data
                .get("cast_audio_output")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .eq_ignore_ascii_case("cast");

        // Tri-state browser audio activity:
        // - Some(true): active PulseAudio sink-input OR DOM <audio>/<video> playing
        // - Some(false): confirmed silent (0 uncorked sink-inputs, or DOM paused when pactl N/A)
        // - None: probe inconclusive (e.g. pactl unavailable on WebAudio/iframe page) -> do not stop
        let browser_audio_active = if pulse_active_sink_inputs.is_some_and(|n| n > 0)
            || media_paused == Some(false)
            || audio_active_field == Some(true)
        {
            Some(true)
        } else if pulse_active_sink_inputs == Some(0)
            || audio_active_field == Some(false)
            || (pulse_active_sink_inputs.is_none() && has_media && media_paused == Some(true))
        {
            Some(false)
        } else {
            None
        };

        if streaming {
            if self.is_ducking_active() || browser_audio_active != Some(false) {
                let mut st = self.browser_idle_state.lock().unwrap();
                st.idle_since = None;
                st.auto_reconnect_armed = false;
                return BrowserIdleAction::None;
            }

            let elapsed = {
                let mut st = self.browser_idle_state.lock().unwrap();
                st.auto_reconnect_armed = false;
                let since = *st.idle_since.get_or_insert(now);
                now.saturating_duration_since(since)
            };

            if elapsed < Duration::from_secs(self.browser_audio_idle_stop_sec) {
                return BrowserIdleAction::None;
            }

            let Some(pid) = self.resolve_player_id().await else {
                return BrowserIdleAction::None;
            };
            let Ok(Value::Array(players)) = self.ma_command("players/all", json!({})).await else {
                return BrowserIdleAction::None;
            };
            let Some(player) = players
                .iter()
                .find(|p| p.get("player_id").and_then(|v| v.as_str()) == Some(pid.as_str()))
            else {
                return BrowserIdleAction::None;
            };

            if !is_ma_player_playing_browser_stream(
                player,
                &self.bridge_url,
                &self.bridge_stream_url,
            ) {
                debug!(
                    "Skipping browser idle-stop: Music Assistant player {pid} is not playing browser stream"
                );
                self.browser_idle_state.lock().unwrap().idle_since = None;
                return BrowserIdleAction::None;
            }

            self.mark_internal_ma_stop();
            match self
                .ma_command("players/cmd/stop", json!({ "player_id": pid }))
                .await
            {
                Ok(_) => {
                    let has_live_tab = has_media
                        || (!active_url.is_empty()
                            && !active_url.eq_ignore_ascii_case("about:blank"));
                    self.set_paused_by_station(false);
                    let mut st = self.browser_idle_state.lock().unwrap();
                    st.idle_since = None;
                    st.auto_reconnect_armed = has_live_tab && !cast_only_audio;
                    info!(
                        "Stopped idle browser audio stream in Music Assistant after {}s without audio (tab preserved, auto_reconnect={})",
                        elapsed.as_secs(),
                        st.auto_reconnect_armed
                    );
                    return BrowserIdleAction::StoppedIdleStream;
                }
                Err(err) => {
                    warn!("Failed to stop idle browser audio stream in Music Assistant: {err}");
                    return BrowserIdleAction::None;
                }
            }
        }

        // streaming == false
        let armed = {
            let mut st = self.browser_idle_state.lock().unwrap();
            st.idle_since = None;
            st.auto_reconnect_armed
        };
        if !armed {
            return BrowserIdleAction::None;
        }

        let has_live_tab =
            has_media || (!active_url.is_empty() && !active_url.eq_ignore_ascii_case("about:blank"));
        if cast_only_audio || !has_live_tab {
            self.browser_idle_state.lock().unwrap().auto_reconnect_armed = false;
            return BrowserIdleAction::None;
        }
        if self.is_ducking_active() || browser_audio_active != Some(true) {
            return BrowserIdleAction::None;
        }

        let Some(pid) = self.resolve_player_id().await else {
            return BrowserIdleAction::None;
        };
        let ma_state = self.ma_player_state().await;
        if ma_state.eq_ignore_ascii_case("playing") {
            // Unrelated Music Assistant playback took over the Station; disarm auto-reconnect.
            self.browser_idle_state.lock().unwrap().auto_reconnect_armed = false;
            return BrowserIdleAction::None;
        }

        self.clear_internal_ma_stop();
        match self
            .ma_command(
                "player_queues/play_media",
                json!({
                    "queue_id": pid,
                    "media": self.bridge_stream_url,
                    "option": "replace",
                }),
            )
            .await
        {
            Ok(_) => {
                self.browser_idle_state.lock().unwrap().auto_reconnect_armed = false;
                info!(
                    "Auto-reconnected Music Assistant to {} after browser audio resumed",
                    self.bridge_stream_url
                );
                BrowserIdleAction::ReconnectedOnActivity
            }
            Err(err) => {
                warn!("Failed to auto-reconnect browser audio stream in Music Assistant: {err}");
                BrowserIdleAction::None
            }
        }
    }

    pub async fn control_browser_bridge(&self, action: &str) -> bool {
        match self
            .client
            .post(format!("{}/session/control", self.bridge_url))
            .timeout(Duration::from_secs(3))
            .json(&json!({ "action": action }))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => resp
                .json::<Value>()
                .await
                .map(|v| v.get("ok").and_then(|b| b.as_bool()).unwrap_or(true))
                .unwrap_or(true),
            Ok(resp) => {
                warn!(
                    "browser-audio-bridge /session/control ({action}) returned HTTP {}",
                    resp.status().as_u16()
                );
                false
            }
            Err(err) => {
                warn!("browser-audio-bridge /session/control ({action}) failed: {err}");
                false
            }
        }
    }

    async fn stop_browser_bridge(&self) -> bool {
        match self
            .client
            .post(format!("{}/session/stop", self.bridge_url))
            .timeout(Duration::from_secs(3))
            .send()
            .await
        {
            Ok(resp) => resp.status().is_success(),
            Err(err) => {
                warn!("browser-audio-bridge /session/stop failed: {err}");
                false
            }
        }
    }

    async fn resume_ma_with_fallback(&self, pid: &str) -> Result<Value> {
        let play_res = self
            .ma_command_with_timeout(
                "players/cmd/play",
                json!({ "player_id": pid }),
                Some(Duration::from_secs(18)),
            )
            .await;
        if let Ok(val) = play_res {
            return Ok(val);
        }
        let err = play_res.unwrap_err();
        warn!("players/cmd/play failed for {pid} ({err}); trying player_queues/play_index fallback");
        let active_queue = self
            .ma_command("player_queues/get_active_queue", json!({ "player_id": pid }))
            .await?;
        let queue_id = active_queue
            .get("queue_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(pid);
        let queue_item_id = active_queue
            .get("current_item")
            .and_then(|item| item.get("queue_item_id"))
            .filter(|v| !v.is_null())
            .cloned()
            .ok_or_else(|| anyhow!("active queue missing current_item.queue_item_id"))?;
        self.ma_command(
            "player_queues/play_index",
            json!({
                "queue_id": queue_id,
                "index": queue_item_id,
                "seek_position": 0,
            }),
        )
        .await
    }

    pub fn duck_volume(&self) -> u8 {
        self.duck_volume.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_duck_volume(&self, level: u8) {
        self.duck_volume.store(
            level.clamp(
                crate::config::MIN_MEDIA_DUCK_VOLUME,
                crate::config::MAX_MEDIA_DUCK_VOLUME,
            ),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    pub fn radio_fixed_gain_db(&self) -> f64 {
        *self.radio_fixed_gain_db.lock().unwrap()
    }

    pub fn set_radio_fixed_gain_db(&self, gain_db: f64) {
        let sanitized = crate::config::sanitize_media_radio_fixed_gain_db(gain_db);
        *self.radio_fixed_gain_db.lock().unwrap() = sanitized;
        if let Ok(mut ensured) = self.providers_ensured.try_lock() {
            *ensured = false;
        }
    }

    pub async fn sync_radio_fixed_gain(&self) {
        *self.providers_ensured.lock().await = false;
        if let Err(err) = self.ensure_streams_radio_normalization_fixed_gain().await {
            warn!(
                "Failed to sync updated radio_fixed_gain_db to Music Assistant streams config: {err}"
            );
        }
    }

    pub fn duck_factor(&self) -> f32 {
        (f32::from(self.duck_volume()) / 100.0).clamp(0.05, 0.80)
    }

    async fn duck_browser_bridge(&self, active: bool) -> BridgeDuckOutcome {
        let payload = if active {
            json!({
                "active": true,
                "factor": self.duck_factor(),
                "mode": "cast",
            })
        } else {
            json!({
                "active": false,
                "mode": "cast",
            })
        };
        match self
            .client
            .post(format!("{}/session/duck", self.bridge_url))
            .timeout(Duration::from_millis(700))
            .json(&payload)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
                Ok(v) if v.get("ducked").and_then(|b| b.as_bool()) == Some(true) => {
                    BridgeDuckOutcome::Ducked
                }
                Ok(_) => BridgeDuckOutcome::NotDucked,
                Err(err) => {
                    warn!(
                        "browser-audio-bridge /session/duck (active={active}) invalid JSON: {err}"
                    );
                    BridgeDuckOutcome::NotDucked
                }
            },
            Ok(resp) => {
                warn!(
                    "browser-audio-bridge /session/duck (active={active}) returned HTTP {}",
                    resp.status().as_u16()
                );
                BridgeDuckOutcome::NotDucked
            }
            Err(err) if err.is_timeout() => {
                warn!("browser-audio-bridge /session/duck (active={active}) timed out: {err}");
                BridgeDuckOutcome::TimedOut
            }
            Err(err) => {
                debug!("browser-audio-bridge /session/duck (active={active}) failed: {err}");
                BridgeDuckOutcome::NotDucked
            }
        }
    }

    pub fn is_ducking_active(&self) -> bool {
        *self.ducking_target.lock().unwrap() != DuckingMode::None
    }

    pub fn set_paused_by_station(&self, val: bool) {
        self.paused_by_station
            .store(val, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn is_paused_by_station(&self) -> bool {
        self.paused_by_station
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn take_paused_by_station(&self) -> bool {
        self.paused_by_station
            .swap(false, std::sync::atomic::Ordering::SeqCst)
    }

    pub fn mark_internal_ma_stop(&self) {
        *self.last_internal_ma_stop_at.lock().unwrap() = Some(Instant::now());
    }

    pub fn clear_internal_ma_stop(&self) {
        *self.last_internal_ma_stop_at.lock().unwrap() = None;
    }

    pub fn is_recent_internal_ma_stop(&self, window: Duration) -> bool {
        self.last_internal_ma_stop_at
            .lock()
            .unwrap()
            .is_some_and(|t| t.elapsed() < window)
    }

    /// Returns true if the Station player's last known `current_media` in Music Assistant
    /// matches this `browser-audio-bridge` stream URL (even if MA already transitioned to idle/paused).
    pub async fn is_ma_player_last_media_browser_stream(&self) -> bool {
        let Some(pid) = self.resolve_player_id().await else {
            return false;
        };
        let Ok(Value::Array(players)) = self.ma_command("players/all", json!({})).await else {
            return false;
        };
        let Some(player) = players
            .iter()
            .find(|p| p.get("player_id").and_then(|v| v.as_str()) == Some(pid.as_str()))
        else {
            return false;
        };
        ma_player_media_matches_browser_stream(player, &self.bridge_url, &self.bridge_stream_url)
    }

    pub async fn control(&self, action: &str, value: Option<&str>) -> bool {
        let act = action.trim().to_ascii_lowercase();
        let is_playback_action = matches!(
            act.as_str(),
            "pause" | "resume" | "next" | "previous" | "stop"
        );
        if is_playback_action {
            self.set_paused_by_station(false);
            if act == "stop" {
                self.reset_browser_idle_state();
            }
        }
        let (browser_streaming, cast_only_audio, use_browser_control) = if is_playback_action {
            let (br_ok, br_data) = self.probe_browser_bridge().await;
            let streaming = br_ok
                && br_data
                    .get("streaming")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            let has_media = br_ok
                && br_data
                    .get("has_media")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            let media_paused = br_data.get("media_paused").and_then(|v| v.as_bool());
            let active_url = br_data
                .get("active_url")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let cast_active = br_ok
                && br_data
                    .get("cast_active")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            let cast_audio_output = if br_ok {
                br_data
                    .get("cast_audio_output")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
            } else {
                ""
            };
            let cast_only = cast_active && cast_audio_output.eq_ignore_ascii_case("cast");
            let use_browser = if streaming || (br_ok && cast_only && has_media) {
                true
            } else if !br_ok {
                false
            } else {
                let has_non_blank_url = !active_url.trim().is_empty()
                    && !active_url.trim().eq_ignore_ascii_case("about:blank");
                if (has_media && media_paused.is_some()) || has_non_blank_url {
                    let is_browser_mode = self.is_browser_playback_mode();
                    let ma_playing = self.ma_player_state().await.eq_ignore_ascii_case("playing");
                    (has_media && media_paused.is_some() && (is_browser_mode || !ma_playing))
                        || (is_browser_mode && has_non_blank_url && !ma_playing)
                } else {
                    false
                }
            };
            (streaming, cast_only, use_browser)
        } else {
            (false, false, false)
        };

        if use_browser_control {
            match act.as_str() {
                "pause" => {
                    let bridge_ok = self.control_browser_bridge("pause").await;
                    if browser_streaming && !cast_only_audio {
                        if let Some(pid) = self.resolve_player_id().await {
                            self.mark_internal_ma_stop();
                            let _ = self
                                .ma_command("players/cmd/stop", json!({ "player_id": pid }))
                                .await;
                        }
                    }
                    return bridge_ok;
                }
                "next" | "previous" => {
                    return self.control_browser_bridge(&act).await;
                }
                "resume" => {
                    self.clear_internal_ma_stop();
                    let ok = self.control_browser_bridge("resume").await;
                    if ok && !browser_streaming && !cast_only_audio {
                        self.reset_browser_idle_state();
                        if let Some(pid) = self.resolve_player_id().await {
                            let _ = self
                                .ma_command(
                                    "player_queues/play_media",
                                    json!({
                                        "queue_id": pid,
                                        "media": self.bridge_stream_url,
                                        "option": "replace",
                                    }),
                                )
                                .await;
                        }
                    }
                    return ok;
                }
                "stop" => {
                    let bridge_ok = self.stop_browser_bridge().await;
                    let ma_ok = if let Some(pid) = self.resolve_player_id().await {
                        self.mark_internal_ma_stop();
                        self.ma_command("players/cmd/stop", json!({ "player_id": pid }))
                            .await
                            .is_ok()
                    } else {
                        false
                    };
                    return bridge_ok || ma_ok;
                }
                _ => {}
            }
        }

        let Some(pid) = self.resolve_player_id().await else {
            return false;
        };
        let res = match act.as_str() {
            "pause" => {
                self.mark_internal_ma_stop();
                self.ma_command("players/cmd/pause", json!({ "player_id": pid }))
                    .await
            }
            "resume" => {
                self.clear_internal_ma_stop();
                self.resume_ma_with_fallback(&pid).await
            }
            "stop" => {
                self.mark_internal_ma_stop();
                self.ma_command("players/cmd/stop", json!({ "player_id": pid }))
                    .await
            }
            "next" => {
                self.ma_command("player_queues/next", json!({ "queue_id": pid }))
                    .await
            }
            "previous" => {
                self.ma_command("player_queues/previous", json!({ "queue_id": pid }))
                    .await
            }
            "volume" => {
                let Some(v) = value else {
                    return false;
                };
                let trimmed = v.trim();
                let target = if trimmed.starts_with('+') || trimmed.starts_with('-') {
                    let now = self.now_playing().await;
                    let cur = now.volume.unwrap_or(40);
                    let delta: i32 = trimmed.parse().unwrap_or(0);
                    (cur + delta).clamp(0, 100)
                } else {
                    trimmed.parse::<f64>().unwrap_or(40.0).round() as i32
                }
                .clamp(0, 100);
                self.ma_command(
                    "players/cmd/volume_set",
                    json!({ "player_id": pid, "volume_level": target }),
                )
                .await
            }
            _ => return false,
        };
        res.is_ok()
    }

    pub fn spawn_set_ducking(self: &std::sync::Arc<Self>, active: bool) {
        let my_epoch = self
            .ducking_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let this = std::sync::Arc::clone(self);
        tokio::spawn(async move {
            this.set_ducking_with_epoch(active, my_epoch).await;
        });
    }

    pub async fn set_ducking(&self, active: bool) {
        let my_epoch = self
            .ducking_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        self.set_ducking_with_epoch(active, my_epoch).await;
    }

    async fn set_ducking_with_epoch(&self, active: bool, my_epoch: u64) {
        let _guard = self.duck_mutex.lock().await;
        if self.ducking_epoch.load(std::sync::atomic::Ordering::SeqCst) != my_epoch {
            return;
        }
        if active {
            if *self.ducking_target.lock().unwrap() != DuckingMode::None {
                return;
            }
            // Directly invoke POST /session/duck (mode="cast") in a single lightweight round-trip
            // without calling GET /status (which triggers Playwright CDP & pactl inspection).
            match self.duck_browser_bridge(true).await {
                BridgeDuckOutcome::Ducked | BridgeDuckOutcome::TimedOut => {
                    *self.ducking_target.lock().unwrap() = DuckingMode::BrowserBridge;
                }
                BridgeDuckOutcome::NotDucked => {
                    if self.ducking_epoch.load(std::sync::atomic::Ordering::SeqCst) != my_epoch {
                        return;
                    }
                    // Pulsar v0.7.0 natively ducks Sendspin to 0.15 during active voice runs.
                    // Temporarily bypass CamillaDSP loudness leveling (when enabled) so the
                    // compressor does not shrink Pulsar's native -16.5 dB ducking depth.
                    *self.ducking_target.lock().unwrap() = DuckingMode::PulsarNative;
                    if let Some(rc) = self.room_correction.lock().unwrap().clone() {
                        rc.notify_ducking(true);
                    }
                }
            }
        } else {
            let prev = {
                let mut guard = self.ducking_target.lock().unwrap();
                let prev = *guard;
                *guard = DuckingMode::None;
                prev
            };
            match prev {
                DuckingMode::None => {}
                DuckingMode::PulsarNative => {
                    if let Some(rc) = self.room_correction.lock().unwrap().clone() {
                        rc.notify_ducking(false);
                    }
                }
                DuckingMode::BrowserBridge => {
                    let _ = self.duck_browser_bridge(false).await;
                }
            }
        }
    }
}

async fn resolve_station_host_to_ip(station_host: &str) -> String {
    let trimmed = station_host.trim();
    if trimmed.parse::<std::net::IpAddr>().is_ok() {
        return trimmed.to_string();
    }
    match tokio::net::lookup_host((trimmed, 0)).await {
        Ok(addrs) => {
            let mut fallback: Option<std::net::IpAddr> = None;
            for sock in addrs {
                let ip = sock.ip();
                if ip.is_ipv4() {
                    debug!("Resolved Station 2 host {trimmed} -> {ip} for Music Assistant sendspin");
                    return ip.to_string();
                }
                if fallback.is_none() {
                    fallback = Some(ip);
                }
            }
            if let Some(ip) = fallback {
                debug!("Resolved Station 2 host {trimmed} -> {ip} for Music Assistant sendspin");
                return ip.to_string();
            }
            warn!("DNS lookup for Station 2 host {trimmed} returned no addresses; passing host as-is");
            trimmed.to_string()
        }
        Err(err) => {
            warn!("Failed to resolve Station 2 host {trimmed} for Music Assistant sendspin: {err}; passing host as-is");
            trimmed.to_string()
        }
    }
}

fn extract_ip_list(val: Option<&Value>) -> Vec<String> {
    let inner = match val {
        Some(Value::Object(map)) => map.get("value"),
        other => other,
    };
    match inner {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect(),
        Some(Value::String(s)) => s
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(ToString::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn build_streams_radio_normalization_payload(gain_db: f64) -> Value {
    let clamped = crate::config::sanitize_media_radio_fixed_gain_db(gain_db);
    json!({
        "domain": "streams",
        "values": {
            "volume_normalization_radio": "fixed_gain",
            "volume_normalization_fixed_gain_radio": clamped,
        },
    })
}

fn extract_config_entry_str(val: Option<&Value>) -> Option<String> {
    match val {
        Some(Value::Object(map)) => map
            .get("value")
            .and_then(|v| v.as_str())
            .or_else(|| map.get("default_value").and_then(|v| v.as_str()))
            .map(|s| s.trim().to_string()),
        Some(Value::String(s)) => Some(s.trim().to_string()),
        _ => None,
    }
}

fn extract_config_entry_f64(val: Option<&Value>) -> Option<f64> {
    match val {
        Some(Value::Object(map)) => map
            .get("value")
            .and_then(|v| v.as_f64())
            .or_else(|| map.get("default_value").and_then(|v| v.as_f64())),
        Some(Value::Number(n)) => n.as_f64(),
        _ => None,
    }
}

fn config_entry_has_option(entry: &Value, target: &str) -> bool {
    let Some(options) = entry.get("options").and_then(|v| v.as_array()) else {
        return false;
    };
    options.iter().any(|opt| match opt {
        Value::Object(map) => {
            if map.get("disabled").and_then(|v| v.as_bool()) == Some(true) {
                return false;
            }
            map.get("value")
                .and_then(|v| v.as_str())
                .map(str::trim)
                == Some(target)
        }
        Value::String(s) => s.trim() == target,
        _ => false,
    })
}

fn extract_sendspin_protocol_player_id(player: &Value) -> Option<String> {
    let pid = player
        .get("player_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(protocols) = player.get("output_protocols").and_then(|v| v.as_array()) {
        let active_proto = player
            .get("active_output_protocol")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let resolve_proto_id = |proto: &Value| -> Option<String> {
            let domain = proto
                .get("protocol_domain")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !domain.eq_ignore_ascii_case("sendspin") {
                return None;
            }
            let out_id = proto
                .get("output_protocol_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            if out_id.eq_ignore_ascii_case("native") {
                pid.map(ToString::to_string)
            } else {
                Some(out_id.to_string())
            }
        };

        if let Some(active) = active_proto {
            for proto in protocols {
                let out_id = proto
                    .get("output_protocol_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim);
                if out_id == Some(active) {
                    if let Some(id) = resolve_proto_id(proto) {
                        return Some(id);
                    }
                }
            }
        }

        for proto in protocols {
            if proto.get("available").and_then(|v| v.as_bool()) == Some(false) {
                continue;
            }
            if let Some(id) = resolve_proto_id(proto) {
                return Some(id);
            }
        }
        for proto in protocols {
            if let Some(id) = resolve_proto_id(proto) {
                return Some(id);
            }
        }
    }

    let provider = player
        .get("provider")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if provider == "sendspin" || provider.starts_with("sendspin") {
        return pid.map(ToString::to_string);
    }
    None
}

fn find_station_sendspin_player_id(players: &[Value], player_name: &str) -> Option<String> {
    let target = player_name.to_lowercase();
    for p in players {
        let name = p
            .get("display_name")
            .or_else(|| p.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();
        if !target.is_empty()
            && (name.contains(&target) || name.contains("sendspin") || name.contains("station"))
        {
            if let Some(id) = extract_sendspin_protocol_player_id(p) {
                return Some(id);
            }
        }
    }
    for p in players {
        if p.get("available").and_then(|v| v.as_bool()).unwrap_or(false) {
            if let Some(id) = extract_sendspin_protocol_player_id(p) {
                return Some(id);
            }
        }
    }
    None
}

fn ma_player_media_matches_browser_stream(
    player: &Value,
    bridge_url: &str,
    bridge_stream_url: &str,
) -> bool {
    let Some(current) = player.get("current_media") else {
        return false;
    };
    let uri = current
        .get("uri")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let orig_uri = current
        .get("custom_data")
        .and_then(|cd| cd.get("original_uri"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();

    let base = bridge_url.trim_end_matches('/');
    let flac_url = format!("{base}/stream.flac");
    let mp3_url = format!("{base}/stream.mp3");

    let matches_stream = |candidate: &str| -> bool {
        if candidate.is_empty() {
            return false;
        }
        (!bridge_stream_url.is_empty() && candidate.contains(bridge_stream_url))
            || (!base.is_empty() && (candidate.contains(&flac_url) || candidate.contains(&mp3_url)))
    };

    matches_stream(uri) || matches_stream(orig_uri)
}

fn is_ma_player_playing_browser_stream(
    player: &Value,
    bridge_url: &str,
    bridge_stream_url: &str,
) -> bool {
    let state = player
        .get("state")
        .or_else(|| player.get("playback_state"))
        .and_then(|v| v.as_str())
        .unwrap_or("idle");
    if state.eq_ignore_ascii_case("idle") || state.eq_ignore_ascii_case("off") {
        return false;
    }

    ma_player_media_matches_browser_stream(player, bridge_url, bridge_stream_url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use std::sync::Arc;
    use tokio::net::TcpListener;

    #[derive(Default)]
    struct MockState {
        ma_commands: tokio::sync::Mutex<Vec<(String, Value)>>,
        bridge_controls: tokio::sync::Mutex<Vec<String>>,
        bridge_ducks: tokio::sync::Mutex<Vec<Value>>,
        bridge_status_calls: std::sync::atomic::AtomicUsize,
        bridge_duck_delay_ms: std::sync::atomic::AtomicU64,
        bridge_stops: tokio::sync::Mutex<usize>,
        streaming: std::sync::atomic::AtomicBool,
        has_media: std::sync::atomic::AtomicBool,
        media_paused: tokio::sync::Mutex<Option<bool>>,
        ma_state: tokio::sync::Mutex<Option<String>>,
        media_title: tokio::sync::Mutex<String>,
        media_artist: tokio::sync::Mutex<String>,
        active_url: tokio::sync::Mutex<String>,
        cast_active: std::sync::atomic::AtomicBool,
        cast_audio_output: tokio::sync::Mutex<String>,
        fail_play: std::sync::atomic::AtomicBool,
    }

    async fn spawn_mock_servers(state: Arc<MockState>) -> (String, String) {
        let ma_state = Arc::clone(&state);
        let ma_app = Router::new().route(
            "/api",
            post(move |Json(body): Json<Value>| {
                let st = Arc::clone(&ma_state);
                async move {
                    let cmd = body["command"].as_str().unwrap_or("").to_string();
                    let args = body["args"].clone();
                    st.ma_commands.lock().await.push((cmd.clone(), args));
                    match cmd.as_str() {
                        "players/all" => {
                            let player_state = st
                                .ma_state
                                .lock()
                                .await
                                .clone()
                                .unwrap_or_else(|| "paused".to_string());
                            Json(json!({
                                "result": [{
                                    "player_id": "station_1",
                                    "display_name": "Яндекс Станция 2",
                                    "available": true,
                                    "state": player_state,
                                    "volume_level": 40
                                }]
                            }))
                        }
                        "players/cmd/play" => {
                            if st.fail_play.load(std::sync::atomic::Ordering::SeqCst) {
                                Json(json!({
                                    "error_code": 500,
                                    "details": "MediaNotFoundError"
                                }))
                            } else {
                                Json(json!({ "result": {} }))
                            }
                        }
                        "player_queues/get_active_queue" => Json(json!({
                            "result": {
                                "queue_id": "queue_station_1",
                                "current_item": {
                                    "queue_item_id": "item_42"
                                }
                            }
                        })),
                        _ => Json(json!({ "result": {} })),
                    }
                }
            }),
        );

        let br_state = Arc::clone(&state);
        let br_app = Router::new()
            .route(
                "/status",
                get({
                    let st = Arc::clone(&br_state);
                    move || {
                        let st = Arc::clone(&st);
                        async move {
                            st.bridge_status_calls
                                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            let streaming = st.streaming.load(std::sync::atomic::Ordering::SeqCst);
                            let has_media = st.has_media.load(std::sync::atomic::Ordering::SeqCst);
                            let media_paused = *st.media_paused.lock().await;
                            let media_title = st.media_title.lock().await.clone();
                            let media_artist = st.media_artist.lock().await.clone();
                            let active_url = st.active_url.lock().await.clone();
                            let cast_active =
                                st.cast_active.load(std::sync::atomic::Ordering::SeqCst);
                            let cast_audio_output = st.cast_audio_output.lock().await.clone();
                            Json(json!({
                                "status": "ok",
                                "streaming": streaming,
                                "has_media": has_media,
                                "media_paused": media_paused,
                                "media_title": media_title,
                                "media_artist": media_artist,
                                "active_url": active_url,
                                "cast_active": cast_active,
                                "cast_audio_output": cast_audio_output
                            }))
                        }
                    }
                }),
            )
            .route(
                "/session/control",
                post({
                    let st = Arc::clone(&br_state);
                    move |Json(body): Json<Value>| {
                        let st = Arc::clone(&st);
                        async move {
                            let act = body["action"].as_str().unwrap_or("").to_string();
                            st.bridge_controls.lock().await.push(act);
                            Json(json!({ "ok": true }))
                        }
                    }
                }),
            )
            .route(
                "/session/duck",
                post({
                    let st = Arc::clone(&br_state);
                    move |Json(body): Json<Value>| {
                        let st = Arc::clone(&st);
                        async move {
                            st.bridge_ducks.lock().await.push(body.clone());
                            let delay = st
                                .bridge_duck_delay_ms
                                .load(std::sync::atomic::Ordering::SeqCst);
                            if delay > 0 {
                                tokio::time::sleep(Duration::from_millis(delay)).await;
                            }
                            let active = body
                                .get("active")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            let cast_audio_active = st
                                .cast_active
                                .load(std::sync::atomic::Ordering::SeqCst)
                                && st
                                    .cast_audio_output
                                    .lock()
                                    .await
                                    .eq_ignore_ascii_case("cast");
                            Json(json!({
                                "ok": true,
                                "ducked": active && cast_audio_active,
                                "mode": "cast",
                                "skipped": !(active && cast_audio_active),
                            }))
                        }
                    }
                }),
            )
            .route(
                "/session/stop",
                post({
                    let st = Arc::clone(&br_state);
                    move || {
                        let st = Arc::clone(&st);
                        async move {
                            *st.bridge_stops.lock().await += 1;
                            Json(json!({ "ok": true }))
                        }
                    }
                }),
            );

        let ma_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ma_addr = ma_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(ma_listener, ma_app).await;
        });

        let br_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let br_addr = br_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(br_listener, br_app).await;
        });

        (format!("http://{ma_addr}"), format!("http://{br_addr}"))
    }

    #[tokio::test]
    async fn test_resume_fallback_and_browser_streaming_routing() {
        let state = Arc::new(MockState::default());
        let (ma_url, bridge_url) = spawn_mock_servers(Arc::clone(&state)).await;

        let cfg = MediaConfig {
            music_assistant_url: ma_url,
            music_assistant_token: crate::config::SecretString::secret("test-token"),
            browser_bridge_url: bridge_url,
            ..MediaConfig::default()
        };
        let mc = MediaClient::new(&cfg).unwrap();

        // 1. Live stream resume fallback when players/cmd/play fails
        state
            .fail_play
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(mc.control("resume", None).await);
        {
            let cmds = state.ma_commands.lock().await;
            assert!(cmds.iter().any(|(c, _)| c == "players/cmd/play"));
            assert!(cmds
                .iter()
                .any(|(c, _)| c == "player_queues/get_active_queue"));
            let play_idx = cmds
                .iter()
                .find(|(c, _)| c == "player_queues/play_index")
                .expect("expected play_index fallback");
            assert_eq!(play_idx.1["queue_id"], "queue_station_1");
            assert_eq!(play_idx.1["index"], "item_42");
            assert_eq!(play_idx.1["seek_position"], 0);
        }

        // 2. When browser_streaming=true, pause pauses bridge AND stops MA stream,
        //    resume/next/previous go to bridge only, volume goes to MA,
        //    and stop stops BOTH bridge and MA.
        state.ma_commands.lock().await.clear();
        state
            .streaming
            .store(true, std::sync::atomic::Ordering::SeqCst);

        for act in ["pause", "resume", "next", "previous"] {
            assert!(mc.control(act, None).await, "failed bridge control {act}");
        }
        assert_eq!(
            *state.bridge_controls.lock().await,
            vec!["pause", "resume", "next", "previous"]
        );
        {
            let cmds = state.ma_commands.lock().await;
            assert_eq!(
                cmds.len(),
                1,
                "only pause should stop MA stream while browser_streaming=true"
            );
            assert_eq!(cmds[0].0, "players/cmd/stop");
        }
        state.ma_commands.lock().await.clear();

        assert!(mc.control("volume", Some("55")).await);
        {
            let cmds = state.ma_commands.lock().await;
            assert_eq!(cmds.len(), 1);
            assert_eq!(cmds[0].0, "players/cmd/volume_set");
            assert_eq!(cmds[0].1["volume_level"], 55);
        }

        assert!(mc.control("stop", None).await);
        assert_eq!(*state.bridge_stops.lock().await, 1);
        assert!(state
            .ma_commands
            .lock()
            .await
            .iter()
            .any(|(c, _)| c == "players/cmd/stop"));
    }

    #[tokio::test]
    async fn test_non_pausing_ducking_pulsar_native_and_cast_bridge() {
        let state = Arc::new(MockState::default());
        let (ma_url, bridge_url) = spawn_mock_servers(Arc::clone(&state)).await;

        let cfg = MediaConfig {
            music_assistant_url: ma_url,
            music_assistant_token: crate::config::SecretString::secret("test-token"),
            browser_bridge_url: bridge_url,
            duck_volume_level: 25,
            ..MediaConfig::default()
        };
        let mc = MediaClient::new(&cfg).unwrap();
        assert!((mc.duck_factor() - 0.25).abs() < 1e-6);

        // 1. Browser streaming to Station 2 Sendspin + MA playing:
        //    set_ducking(true/false) NEVER pauses/resumes MA or browser-bridge,
        //    and keeps is_ducking_active() == true under PulsarNative until set_ducking(false).
        state
            .streaming
            .store(true, std::sync::atomic::Ordering::SeqCst);
        state
            .has_media
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *state.media_paused.lock().await = Some(false);
        *state.ma_state.lock().await = Some("playing".to_string());

        mc.set_ducking(true).await;
        assert!(mc.is_ducking_active());
        assert_eq!(
            state
                .bridge_status_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "set_ducking(true) must NOT call GET /status"
        );
        assert!(
            state.bridge_controls.lock().await.is_empty(),
            "set_ducking(true) must never pause browser-bridge"
        );
        assert!(
            state.ma_commands.lock().await.is_empty(),
            "set_ducking(true) must never pause Music Assistant"
        );
        // Single fast POST /session/duck(mode="cast") returned ducked=false -> PulsarNative
        assert_eq!(state.bridge_ducks.lock().await.len(), 1);
        assert_eq!(state.bridge_ducks.lock().await[0]["active"], json!(true));
        assert_eq!(state.bridge_ducks.lock().await[0]["mode"], json!("cast"));

        // set_ducking(false) under PulsarNative does NOT call /session/duck again
        mc.set_ducking(false).await;
        assert!(!mc.is_ducking_active());
        assert!(state.bridge_controls.lock().await.is_empty());
        assert!(state.ma_commands.lock().await.is_empty());
        assert_eq!(state.bridge_ducks.lock().await.len(), 1);

        // 2. Pure Music Assistant playback (no browser streaming): still NEVER pauses/resumes MA
        state.bridge_ducks.lock().await.clear();
        state
            .streaming
            .store(false, std::sync::atomic::Ordering::SeqCst);
        state
            .has_media
            .store(false, std::sync::atomic::Ordering::SeqCst);
        mc.set_ducking(true).await;
        assert!(mc.is_ducking_active());
        mc.set_ducking(false).await;
        assert!(!mc.is_ducking_active());
        assert!(state.ma_commands.lock().await.is_empty());
        assert!(state.bridge_controls.lock().await.is_empty());
        assert_eq!(state.bridge_ducks.lock().await.len(), 1);

        // 3. Chromecast TV with audio_output="cast": calls POST /session/duck true/false with duck_factor
        state.bridge_ducks.lock().await.clear();
        state
            .cast_active
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *state.cast_audio_output.lock().await = "cast".to_string();

        mc.set_ducking(true).await;
        assert!(mc.is_ducking_active());
        // Idempotent second call must not send duplicate /session/duck
        mc.set_ducking(true).await;
        // set_paused_by_station(false) must preserve BrowserBridge ducking so set_ducking(false) still restores Cast
        mc.set_paused_by_station(false);
        mc.set_ducking(false).await;
        assert!(!mc.is_ducking_active());

        {
            let ducks = state.bridge_ducks.lock().await;
            assert_eq!(ducks.len(), 2);
            assert_eq!(ducks[0]["active"], json!(true));
            assert_eq!(ducks[0]["mode"], json!("cast"));
            assert!((ducks[0]["factor"].as_f64().unwrap() - 0.25).abs() < 1e-5);
            assert_eq!(ducks[1]["active"], json!(false));
            assert_eq!(ducks[1]["mode"], json!("cast"));
        }
        assert!(state.bridge_controls.lock().await.is_empty());
        assert!(state.ma_commands.lock().await.is_empty());
        assert_eq!(
            state
                .bridge_status_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "set_ducking must never call GET /status"
        );

        // 4. Timeout on POST /session/duck(active=true) still sets BrowserBridge so set_ducking(false)
        //    attempts a safe un-duck once bridge responds again.
        state.bridge_ducks.lock().await.clear();
        state
            .bridge_duck_delay_ms
            .store(900, std::sync::atomic::Ordering::SeqCst);
        mc.set_ducking(true).await;
        assert!(mc.is_ducking_active());
        state
            .bridge_duck_delay_ms
            .store(0, std::sync::atomic::Ordering::SeqCst);
        mc.set_ducking(false).await;
        assert!(!mc.is_ducking_active());
        let ducks = state.bridge_ducks.lock().await;
        assert_eq!(ducks.len(), 2);
        assert_eq!(ducks[0]["active"], json!(true));
        assert_eq!(ducks[1]["active"], json!(false));
    }

    #[tokio::test]
    async fn test_resume_browser_when_not_streaming_restarts_ma_stream() {
        let state = Arc::new(MockState::default());
        let (ma_url, bridge_url) = spawn_mock_servers(Arc::clone(&state)).await;
        let expected_stream = format!("{bridge_url}/stream.flac");

        let cfg = MediaConfig {
            music_assistant_url: ma_url,
            music_assistant_token: crate::config::SecretString::secret("test-token"),
            browser_bridge_url: bridge_url,
            ..MediaConfig::default()
        };
        let mc = MediaClient::new(&cfg).unwrap();

        state
            .streaming
            .store(false, std::sync::atomic::Ordering::SeqCst);
        state
            .has_media
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *state.media_paused.lock().await = Some(true);
        *state.ma_state.lock().await = Some("idle".to_string());
        *state.media_title.lock().await = "YouTube Track".to_string();
        *state.media_artist.lock().await = "Artist".to_string();

        // now_playing reflects bridge metadata when has_media=true, streaming=false, MA idle
        let np = mc.now_playing().await;
        assert_eq!(np.state, "paused");
        assert_eq!(np.title, "YouTube Track");
        assert_eq!(np.artist, "Artist");

        // control("resume") resumes bridge AND triggers player_queues/play_media with stream.mp3
        assert!(mc.control("resume", None).await);
        assert_eq!(*state.bridge_controls.lock().await, vec!["resume"]);
        let cmds = state.ma_commands.lock().await;
        let play_media = cmds
            .iter()
            .find(|(c, _)| c == "player_queues/play_media")
            .expect("expected player_queues/play_media to reconnect stream.mp3");
        assert_eq!(play_media.1["media"], expected_stream);
    }

    #[tokio::test]
    async fn test_browser_mode_and_cast_routing_without_ma_fallback() {
        let state = Arc::new(MockState::default());
        let (ma_url, bridge_url) = spawn_mock_servers(Arc::clone(&state)).await;
        let tmp = tempfile::tempdir().unwrap();
        let settings_file = tmp.path().join("media_playback.json");
        std::fs::write(&settings_file, r#"{"mode":"browser"}"#).unwrap();

        let cfg = MediaConfig {
            music_assistant_url: ma_url,
            music_assistant_token: crate::config::SecretString::secret("test-token"),
            browser_bridge_url: bridge_url,
            media_settings_file: settings_file,
            default_playback_mode: crate::config::MediaPlaybackMode::Link,
            ..MediaConfig::default()
        };
        let mc = MediaClient::new(&cfg).unwrap();

        // streaming=false, has_media=true, media_paused=Some(false), MA="playing" in browser mode
        state
            .streaming
            .store(false, std::sync::atomic::Ordering::SeqCst);
        state
            .has_media
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *state.media_paused.lock().await = Some(false);
        *state.ma_state.lock().await = Some("playing".to_string());

        // set_ducking(true) enters non-pausing PulsarNative ducking (never pauses browser or MA)
        mc.set_ducking(true).await;
        assert!(mc.is_ducking_active());
        assert!(state.bridge_controls.lock().await.is_empty());
        assert!(state.ma_commands.lock().await.is_empty());

        // set_ducking(false) resets is_ducking_active()
        mc.set_ducking(false).await;
        assert!(!mc.is_ducking_active());
        assert!(state.bridge_controls.lock().await.is_empty());

        // control("pause") in browser mode with streaming=false routes to bridge, never MA
        assert!(mc.control("pause", None).await);
        assert_eq!(*state.bridge_controls.lock().await, vec!["pause"]);
        assert!(
            !state
                .ma_commands
                .lock()
                .await
                .iter()
                .any(|(c, _)| c == "players/cmd/pause"),
            "pause must not fall through to MA in browser mode"
        );

        // Cast mode with audio_output="cast": resume must NOT reconnect /stream.mp3 to MA
        state.bridge_controls.lock().await.clear();
        state.ma_commands.lock().await.clear();
        state
            .cast_active
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *state.cast_audio_output.lock().await = "cast".to_string();
        *state.media_paused.lock().await = Some(true);

        assert!(mc.control("resume", None).await);
        assert_eq!(*state.bridge_controls.lock().await, vec!["resume"]);
        assert!(
            !state
                .ma_commands
                .lock()
                .await
                .iter()
                .any(|(c, _)| c == "player_queues/play_media"),
            "resume must not reconnect stream.mp3 when cast_audio_output=cast"
        );

        // MEDIUM-1a: mode == "browser" + empty browser (active_url == "", has_media == false, streaming == false)
        // + playing MA -> routes to Music Assistant, NOT browser
        state.bridge_controls.lock().await.clear();
        state.ma_commands.lock().await.clear();
        state
            .cast_active
            .store(false, std::sync::atomic::Ordering::SeqCst);
        state
            .has_media
            .store(false, std::sync::atomic::Ordering::SeqCst);
        *state.media_paused.lock().await = None;
        *state.active_url.lock().await = String::new();
        *state.ma_state.lock().await = Some("playing".to_string());

        assert!(mc.control("pause", None).await);
        assert!(state.bridge_controls.lock().await.is_empty());
        assert!(state
            .ma_commands
            .lock()
            .await
            .iter()
            .any(|(c, _)| c == "players/cmd/pause"));

        // MEDIUM-1b: mode == "browser" + non-empty active_url + has_media == false + streaming == false
        // + !ma_playing -> routes to browser, NOT Music Assistant
        state.bridge_controls.lock().await.clear();
        state.ma_commands.lock().await.clear();
        *state.active_url.lock().await = "https://example.com/player".to_string();
        *state.ma_state.lock().await = Some("idle".to_string());

        assert!(mc.control("pause", None).await);
        assert_eq!(*state.bridge_controls.lock().await, vec!["pause"]);
        assert!(!state
            .ma_commands
            .lock()
            .await
            .iter()
            .any(|(c, _)| c == "players/cmd/pause"));
    }

    #[test]
    fn test_build_streams_radio_normalization_payload() {
        let default_payload =
            build_streams_radio_normalization_payload(crate::config::DEFAULT_MEDIA_RADIO_FIXED_GAIN_DB);
        assert_eq!(default_payload["domain"], "streams");
        assert_eq!(
            default_payload["values"],
            json!({
                "volume_normalization_radio": "fixed_gain",
                "volume_normalization_fixed_gain_radio": -7.0,
            })
        );

        let clamped_low = build_streams_radio_normalization_payload(-99.0);
        assert_eq!(
            clamped_low["values"]["volume_normalization_fixed_gain_radio"],
            json!(-20.0)
        );

        let clamped_high = build_streams_radio_normalization_payload(42.0);
        assert_eq!(
            clamped_high["values"]["volume_normalization_fixed_gain_radio"],
            json!(10.0)
        );

        let non_finite = build_streams_radio_normalization_payload(f64::NAN);
        assert_eq!(
            non_finite["values"]["volume_normalization_fixed_gain_radio"],
            json!(-7.0)
        );
    }

    #[tokio::test]
    async fn test_ma_autoconfig_radio_normalization_and_sendspin_format() {
        #[derive(Default)]
        struct ConfigMockState {
            ma_commands: tokio::sync::Mutex<Vec<(String, Value)>>,
            radio_norm: tokio::sync::Mutex<String>,
            radio_fixed_gain_db: tokio::sync::Mutex<f64>,
            sendspin_format: tokio::sync::Mutex<String>,
            sendspin_options: tokio::sync::Mutex<Vec<Value>>,
        }

        let st = Arc::new(ConfigMockState {
            radio_norm: tokio::sync::Mutex::new("fallback_dynamic".to_string()),
            radio_fixed_gain_db: tokio::sync::Mutex::new(-6.0),
            sendspin_format: tokio::sync::Mutex::new("automatic".to_string()),
            sendspin_options: tokio::sync::Mutex::new(vec![
                json!({ "value": "automatic", "title": "Automatic" }),
                json!({ "value": "opus:48000:16:2", "title": "OPUS 48kHz/16bit stereo" }),
                json!({ "value": "flac:48000:16:2", "title": "FLAC 48kHz/16bit stereo" }),
            ]),
            ..Default::default()
        });

        let st_srv = Arc::clone(&st);
        let ma_app = Router::new().route(
            "/api",
            post(move |Json(body): Json<Value>| {
                let s = Arc::clone(&st_srv);
                async move {
                    let cmd = body["command"].as_str().unwrap_or("").to_string();
                    let args = body["args"].clone();
                    s.ma_commands.lock().await.push((cmd.clone(), args.clone()));
                    match cmd.as_str() {
                        "config/providers/get" => Json(json!({
                            "result": {
                                "values": {
                                    "manual_discovery_ip_addresses": { "value": ["192.0.2.240"] }
                                }
                            }
                        })),
                        "config/providers" => Json(json!({
                            "result": [{ "domain": "radiobrowser" }]
                        })),
                        "config/core/get" => {
                            let val = s.radio_norm.lock().await.clone();
                            let gain = *s.radio_fixed_gain_db.lock().await;
                            Json(json!({
                                "result": {
                                    "domain": "streams",
                                    "values": {
                                        "volume_normalization_radio": {
                                            "key": "volume_normalization_radio",
                                            "default_value": "fallback_dynamic",
                                            "value": val
                                        },
                                        "volume_normalization_fixed_gain_radio": {
                                            "key": "volume_normalization_fixed_gain_radio",
                                            "default_value": -6.0,
                                            "value": gain
                                        },
                                        "volume_normalization_tracks": {
                                            "key": "volume_normalization_tracks",
                                            "value": "fallback_dynamic"
                                        }
                                    }
                                }
                            }))
                        }
                        "config/core/save" => {
                            if let Some(v) = args["values"]["volume_normalization_radio"].as_str() {
                                *s.radio_norm.lock().await = v.to_string();
                            }
                            if let Some(g) =
                                args["values"]["volume_normalization_fixed_gain_radio"].as_f64()
                            {
                                *s.radio_fixed_gain_db.lock().await = g;
                            }
                            Json(json!({ "result": {} }))
                        }
                        "players/all" => Json(json!({
                            "result": [{
                                "player_id": "universal_station",
                                "display_name": "Яндекс Станция 2",
                                "provider": "universal",
                                "available": true,
                                "active_output_protocol": "sendspin_station_proto",
                                "output_protocols": [
                                    {
                                        "output_protocol_id": "sendspin_station_proto",
                                        "protocol_domain": "sendspin",
                                        "is_native": false,
                                        "available": true
                                    }
                                ]
                            }]
                        })),
                        "config/players/get" => {
                            let val = s.sendspin_format.lock().await.clone();
                            let opts = s.sendspin_options.lock().await.clone();
                            Json(json!({
                                "result": {
                                    "player_id": args["player_id"],
                                    "values": {
                                        "preferred_sendspin_format": {
                                            "key": "preferred_sendspin_format",
                                            "default_value": "automatic",
                                            "value": val,
                                            "options": opts
                                        },
                                        "sendspin_static_delay": {
                                            "key": "sendspin_static_delay",
                                            "value": 0
                                        }
                                    }
                                }
                            }))
                        }
                        "config/players/save" => {
                            if let Some(v) = args["values"]["preferred_sendspin_format"].as_str() {
                                *s.sendspin_format.lock().await = v.to_string();
                            }
                            Json(json!({ "result": {} }))
                        }
                        _ => Json(json!({ "result": {} })),
                    }
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, ma_app).await;
        });

        let base_cfg = MediaConfig {
            music_assistant_url: format!("http://{addr}"),
            music_assistant_token: crate::config::SecretString::secret("test-token"),
            ..MediaConfig::default()
        };
        let mc = MediaClient::new(&base_cfg).unwrap();

        // 1. First run sets volume_normalization_radio=fixed_gain (-7.0 dB) and preferred_sendspin_format=opus:48000:16:2
        mc.ensure_station_and_default_providers("192.0.2.240").await;
        assert_eq!(*st.radio_norm.lock().await, "fixed_gain");
        assert!((*st.radio_fixed_gain_db.lock().await - -7.0).abs() < 1e-6);
        assert_eq!(*st.sendspin_format.lock().await, "opus:48000:16:2");
        {
            let cmds = st.ma_commands.lock().await;
            let core_save = cmds
                .iter()
                .find(|(c, _)| c == "config/core/save")
                .expect("expected config/core/save");
            assert_eq!(core_save.1["domain"], "streams");
            assert_eq!(
                core_save.1["values"],
                json!({
                    "volume_normalization_radio": "fixed_gain",
                    "volume_normalization_fixed_gain_radio": -7.0,
                })
            );

            let player_save = cmds
                .iter()
                .find(|(c, _)| c == "config/players/save")
                .expect("expected config/players/save");
            assert_eq!(player_save.1["player_id"], "sendspin_station_proto");
            assert_eq!(
                player_save.1["values"],
                json!({ "preferred_sendspin_format": "opus:48000:16:2" })
            );
        }

        // 2. Fresh MediaClient when already configured is idempotent (no save calls)
        st.ma_commands.lock().await.clear();
        let mc2 = MediaClient::new(&base_cfg).unwrap();
        mc2.ensure_station_and_default_providers("192.0.2.240").await;
        {
            let cmds = st.ma_commands.lock().await;
            assert!(!cmds.iter().any(|(c, _)| c == "config/core/save"));
            assert!(!cmds.iter().any(|(c, _)| c == "config/players/save"));
        }

        // 3. Previously auto-configured "disabled" migrates cleanly to fixed_gain (-7.0 dB)
        st.ma_commands.lock().await.clear();
        *st.radio_norm.lock().await = "disabled".to_string();
        *st.radio_fixed_gain_db.lock().await = -6.0;
        let mc_migrate = MediaClient::new(&base_cfg).unwrap();
        mc_migrate.ensure_station_and_default_providers("192.0.2.240").await;
        assert_eq!(*st.radio_norm.lock().await, "fixed_gain");
        assert!((*st.radio_fixed_gain_db.lock().await - -7.0).abs() < 1e-6);

        // 4. Manual user choices (measurement_only / flac:48000:16:2) are NOT overwritten
        st.ma_commands.lock().await.clear();
        *st.radio_norm.lock().await = "measurement_only".to_string();
        *st.sendspin_format.lock().await = "flac:48000:16:2".to_string();
        let mc3 = MediaClient::new(&base_cfg).unwrap();
        mc3.ensure_station_and_default_providers("192.0.2.240").await;
        assert_eq!(*st.radio_norm.lock().await, "measurement_only");
        assert_eq!(*st.sendspin_format.lock().await, "flac:48000:16:2");
        {
            let cmds = st.ma_commands.lock().await;
            assert!(!cmds.iter().any(|(c, _)| c == "config/core/save"));
            assert!(!cmds.iter().any(|(c, _)| c == "config/players/save"));
        }

        // 5. Empty SENDSPIN_PREFERRED_FORMAT leaves Sendspin player untouched
        st.ma_commands.lock().await.clear();
        *st.radio_norm.lock().await = "fixed_gain".to_string();
        *st.radio_fixed_gain_db.lock().await = -7.0;
        *st.sendspin_format.lock().await = "automatic".to_string();
        let disabled_cfg = MediaConfig {
            sendspin_preferred_format: String::new(),
            ..base_cfg
        };
        let mc4 = MediaClient::new(&disabled_cfg).unwrap();
        mc4.ensure_station_and_default_providers("192.0.2.240").await;
        assert_eq!(*st.sendspin_format.lock().await, "automatic");
        assert!(
            !st.ma_commands
                .lock()
                .await
                .iter()
                .any(|(c, _)| c == "config/players/get" || c == "config/players/save")
        );

        srv.abort();
    }

    #[tokio::test]
    async fn test_browser_idle_stop_ducking_unrelated_ma_and_reconnect() {
        #[derive(Default)]
        struct IdleMockState {
            ma_commands: tokio::sync::Mutex<Vec<(String, Value)>>,
            bridge_controls: tokio::sync::Mutex<Vec<String>>,
            bridge_stops: tokio::sync::Mutex<usize>,
            ma_state: tokio::sync::Mutex<String>,
            ma_current_uri: tokio::sync::Mutex<String>,
        }

        let st = Arc::new(IdleMockState {
            ma_state: tokio::sync::Mutex::new("playing".to_string()),
            ..Default::default()
        });

        let st_ma = Arc::clone(&st);
        let ma_app = Router::new().route(
            "/api",
            post(move |Json(body): Json<Value>| {
                let s = Arc::clone(&st_ma);
                async move {
                    let cmd = body["command"].as_str().unwrap_or("").to_string();
                    let args = body["args"].clone();
                    s.ma_commands.lock().await.push((cmd.clone(), args));
                    match cmd.as_str() {
                        "players/all" => {
                            let state = s.ma_state.lock().await.clone();
                            let uri = s.ma_current_uri.lock().await.clone();
                            Json(json!({
                                "result": [{
                                    "player_id": "station_1",
                                    "display_name": "Яндекс Станция 2",
                                    "available": true,
                                    "state": state,
                                    "current_media": { "uri": uri }
                                }]
                            }))
                        }
                        "players/cmd/stop" => {
                            *s.ma_state.lock().await = "idle".to_string();
                            Json(json!({ "result": {} }))
                        }
                        _ => Json(json!({ "result": {} })),
                    }
                }
            }),
        );

        let st_br = Arc::clone(&st);
        let br_app = Router::new()
            .route(
                "/status",
                get(|| async {
                    Json(json!({
                        "status": "ok",
                        "streaming": false,
                        "has_media": true,
                        "media_paused": true,
                        "active_url": "https://music.youtube.com/watch?v=1"
                    }))
                }),
            )
            .route(
                "/session/control",
                post(move |Json(body): Json<Value>| {
                    let s = Arc::clone(&st_br);
                    async move {
                        let act = body["action"].as_str().unwrap_or("").to_string();
                        s.bridge_controls.lock().await.push(act);
                        Json(json!({ "ok": true }))
                    }
                }),
            )
            .route(
                "/session/stop",
                post({
                    let s = Arc::clone(&st);
                    move || {
                        let s = Arc::clone(&s);
                        async move {
                            *s.bridge_stops.lock().await += 1;
                            Json(json!({ "ok": true }))
                        }
                    }
                }),
            );

        let ma_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ma_addr = ma_listener.local_addr().unwrap();
        let ma_srv = tokio::spawn(async move {
            let _ = axum::serve(ma_listener, ma_app).await;
        });

        let br_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let br_addr = br_listener.local_addr().unwrap();
        let br_srv = tokio::spawn(async move {
            let _ = axum::serve(br_listener, br_app).await;
        });

        let bridge_url = format!("http://{br_addr}");
        let expected_stream = format!("{bridge_url}/stream.flac");
        *st.ma_current_uri.lock().await = format!("builtin://radio/{expected_stream}");

        let cfg = MediaConfig {
            music_assistant_url: format!("http://{ma_addr}"),
            music_assistant_token: crate::config::SecretString::secret("test-token"),
            browser_bridge_url: bridge_url,
            browser_audio_idle_stop_sec: 180,
            ..MediaConfig::default()
        };
        let mc = MediaClient::new(&cfg).unwrap();
        let t0 = Instant::now();

        let silent_status = json!({
            "streaming": true,
            "has_media": true,
            "media_paused": true,
            "pulse_active_sink_inputs": 0,
            "audio_active": false,
            "active_url": "https://music.youtube.com/watch?v=1"
        });
        let webaudio_active_status = json!({
            "streaming": true,
            "has_media": false,
            "media_paused": null,
            "pulse_active_sink_inputs": 1,
            "audio_active": true,
            "active_url": "https://example.com/webaudio"
        });

        // 1. WebAudio active (has_media=false, pulse_active_sink_inputs=1) -> never stops
        assert_eq!(
            mc.evaluate_browser_idle_stop_at(true, &webaudio_active_status, t0)
                .await,
            BrowserIdleAction::None
        );
        assert_eq!(
            mc.evaluate_browser_idle_stop_at(
                true,
                &webaudio_active_status,
                t0 + Duration::from_secs(600)
            )
            .await,
            BrowserIdleAction::None
        );

        // 2. Activity before timeout resets idle timer
        assert_eq!(
            mc.evaluate_browser_idle_stop_at(true, &silent_status, t0).await,
            BrowserIdleAction::None
        );
        assert_eq!(
            mc.evaluate_browser_idle_stop_at(true, &silent_status, t0 + Duration::from_secs(120))
                .await,
            BrowserIdleAction::None
        );
        assert_eq!(
            mc.evaluate_browser_idle_stop_at(
                true,
                &webaudio_active_status,
                t0 + Duration::from_secs(130)
            )
            .await,
            BrowserIdleAction::None
        );
        // Starts counting fresh at t0+140 -> at t0+250 (110s elapsed) must NOT stop yet
        assert_eq!(
            mc.evaluate_browser_idle_stop_at(true, &silent_status, t0 + Duration::from_secs(140))
                .await,
            BrowserIdleAction::None
        );
        assert_eq!(
            mc.evaluate_browser_idle_stop_at(true, &silent_status, t0 + Duration::from_secs(250))
                .await,
            BrowserIdleAction::None
        );

        // 3. Ducking active -> resets timer and NEVER stops stream
        *mc.ducking_target.lock().unwrap() = DuckingMode::BrowserBridge;
        assert_eq!(
            mc.evaluate_browser_idle_stop_at(true, &silent_status, t0 + Duration::from_secs(500))
                .await,
            BrowserIdleAction::None
        );
        *mc.ducking_target.lock().unwrap() = DuckingMode::None;

        // 4. Unrelated MA playback -> NEVER stops MA
        *st.ma_current_uri.lock().await = "radiobrowser://radio/999".to_string();
        assert_eq!(
            mc.evaluate_browser_idle_stop_at(true, &silent_status, t0 + Duration::from_secs(600))
                .await,
            BrowserIdleAction::None
        );
        assert_eq!(
            mc.evaluate_browser_idle_stop_at(true, &silent_status, t0 + Duration::from_secs(800))
                .await,
            BrowserIdleAction::None
        );
        assert!(
            !st.ma_commands
                .lock()
                .await
                .iter()
                .any(|(c, _)| c == "players/cmd/stop")
        );

        // 5. Playing browser stream + silent >= 180s -> stops MA only, preserves browser tab,
        //    and clears stale paused_by_station flag.
        *st.ma_current_uri.lock().await = format!("builtin://radio/{expected_stream}");
        st.ma_commands.lock().await.clear();
        mc.set_paused_by_station(true);
        assert_eq!(
            mc.evaluate_browser_idle_stop_at(true, &silent_status, t0 + Duration::from_secs(900))
                .await,
            BrowserIdleAction::None
        );
        assert_eq!(
            mc.evaluate_browser_idle_stop_at(true, &silent_status, t0 + Duration::from_secs(1080))
                .await,
            BrowserIdleAction::StoppedIdleStream
        );
        assert!(
            !mc.take_paused_by_station(),
            "StoppedIdleStream must clear paused_by_station"
        );
        assert!(st
            .ma_commands
            .lock()
            .await
            .iter()
            .any(|(c, _)| c == "players/cmd/stop"));
        assert_eq!(*st.bridge_stops.lock().await, 0, "browser tab must NOT be closed");

        // 6. Manual Play in browser via noVNC after idle-stop -> auto-reconnects MA to /stream.flac
        st.ma_commands.lock().await.clear();
        let resumed_in_novnc = json!({
            "streaming": false,
            "has_media": true,
            "media_paused": false,
            "pulse_active_sink_inputs": 1,
            "audio_active": true,
            "active_url": "https://music.youtube.com/watch?v=1"
        });
        assert_eq!(
            mc.evaluate_browser_idle_stop_at(true, &resumed_in_novnc, t0 + Duration::from_secs(1100))
                .await,
            BrowserIdleAction::ReconnectedOnActivity
        );
        {
            let cmds = st.ma_commands.lock().await;
            let play = cmds
                .iter()
                .find(|(c, _)| c == "player_queues/play_media")
                .expect("expected auto-reconnect player_queues/play_media");
            assert_eq!(play.1["media"], expected_stream);
        }

        // 7. Explicit resume via control("resume") after idle-stop also reconnects MA to /stream.flac
        st.ma_commands.lock().await.clear();
        assert!(mc.control("resume", None).await);
        assert_eq!(*st.bridge_controls.lock().await, vec!["resume"]);
        {
            let cmds = st.ma_commands.lock().await;
            let play = cmds
                .iter()
                .find(|(c, _)| c == "player_queues/play_media")
                .expect("expected resume player_queues/play_media");
            assert_eq!(play.1["media"], expected_stream);
        }

        // 8. If unrelated MA playback takes over after idle-stop, manual Play in browser does NOT hijack MA
        *st.ma_state.lock().await = "playing".to_string();
        *st.ma_current_uri.lock().await = format!("builtin://radio/{expected_stream}");
        assert_eq!(
            mc.evaluate_browser_idle_stop_at(true, &silent_status, t0 + Duration::from_secs(1200))
                .await,
            BrowserIdleAction::None
        );
        assert_eq!(
            mc.evaluate_browser_idle_stop_at(true, &silent_status, t0 + Duration::from_secs(1400))
                .await,
            BrowserIdleAction::StoppedIdleStream
        );
        *st.ma_state.lock().await = "playing".to_string();
        *st.ma_current_uri.lock().await = "radiobrowser://radio/other".to_string();
        st.ma_commands.lock().await.clear();
        assert_eq!(
            mc.evaluate_browser_idle_stop_at(true, &resumed_in_novnc, t0 + Duration::from_secs(1420))
                .await,
            BrowserIdleAction::None
        );
        assert!(
            !st.ma_commands
                .lock()
                .await
                .iter()
                .any(|(c, _)| c == "player_queues/play_media"),
            "auto-reconnect must disarm when unrelated MA playback is playing"
        );

        // 9. BROWSER_AUDIO_IDLE_STOP_SEC=0 disables idle-stop completely
        let disabled_cfg = MediaConfig {
            browser_audio_idle_stop_sec: 0,
            ..cfg
        };
        let mc_disabled = MediaClient::new(&disabled_cfg).unwrap();
        *st.ma_current_uri.lock().await = format!("builtin://radio/{expected_stream}");
        st.ma_commands.lock().await.clear();
        assert_eq!(
            mc_disabled
                .evaluate_browser_idle_stop_at(true, &silent_status, t0)
                .await,
            BrowserIdleAction::None
        );
        assert_eq!(
            mc_disabled
                .evaluate_browser_idle_stop_at(true, &silent_status, t0 + Duration::from_secs(9999))
                .await,
            BrowserIdleAction::None
        );
        assert!(st.ma_commands.lock().await.is_empty());

        ma_srv.abort();
        br_srv.abort();
    }

    #[tokio::test]
    async fn test_control_stop_non_browser_branch_resets_auto_reconnect_armed() {
        use axum::{routing::get, routing::post, Json, Router};
        use tokio::net::TcpListener;

        let ma_commands: Arc<tokio::sync::Mutex<Vec<String>>> =
            Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let bridge_stops: Arc<tokio::sync::Mutex<usize>> = Arc::new(tokio::sync::Mutex::new(0));

        let ma_cmds_srv = Arc::clone(&ma_commands);
        let ma_app = Router::new().route(
            "/api",
            post(move |Json(body): Json<Value>| {
                let cmds = Arc::clone(&ma_cmds_srv);
                async move {
                    let cmd = body["command"].as_str().unwrap_or("").to_string();
                    cmds.lock().await.push(cmd.clone());
                    match cmd.as_str() {
                        "players/all" => Json(json!({
                            "result": [{
                                "player_id": "engram-station-2",
                                "name": "ENGRAM Station 2",
                                "available": true,
                                "state": "idle",
                            }]
                        })),
                        _ => Json(json!({ "result": {} })),
                    }
                }
            }),
        );

        let br_stops_srv = Arc::clone(&bridge_stops);
        let br_app = Router::new()
            .route(
                "/status",
                get(|| async {
                    // Non-browser branch: no streaming, no media, blank active_url -> use_browser_control=false
                    Json(json!({
                        "status": "ok",
                        "streaming": false,
                        "has_media": false,
                        "active_url": "about:blank"
                    }))
                }),
            )
            .route(
                "/session/stop",
                post(move || {
                    let stops = Arc::clone(&br_stops_srv);
                    async move {
                        *stops.lock().await += 1;
                        Json(json!({ "ok": true }))
                    }
                }),
            );

        let ma_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ma_addr = ma_listener.local_addr().unwrap();
        let ma_srv = tokio::spawn(async move {
            let _ = axum::serve(ma_listener, ma_app).await;
        });

        let br_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let br_addr = br_listener.local_addr().unwrap();
        let br_srv = tokio::spawn(async move {
            let _ = axum::serve(br_listener, br_app).await;
        });

        let cfg = MediaConfig {
            music_assistant_url: format!("http://{ma_addr}"),
            music_assistant_token: crate::config::SecretString::secret("test-token"),
            browser_bridge_url: format!("http://{br_addr}"),
            browser_audio_idle_stop_sec: 180,
            ..MediaConfig::default()
        };
        let mc = MediaClient::new(&cfg).unwrap();

        // Simulate armed auto-reconnect after an earlier idle-stop
        mc.browser_idle_state.lock().unwrap().auto_reconnect_armed = true;

        // control("stop") routes through the non-browser (MA) branch
        assert!(mc.control("stop", None).await);
        assert_eq!(
            *bridge_stops.lock().await,
            0,
            "control(\"stop\") must have taken the non-browser MA branch"
        );
        assert!(
            ma_commands.lock().await.iter().any(|c| c == "players/cmd/stop"),
            "MA must have received players/cmd/stop"
        );
        assert!(
            !mc.browser_idle_state.lock().unwrap().auto_reconnect_armed,
            "control(\"stop\") in non-browser branch must disarm auto_reconnect_armed"
        );

        // Subsequent browser audio activity must NOT auto-reconnect MA
        ma_commands.lock().await.clear();
        let resumed_in_novnc = json!({
            "streaming": false,
            "has_media": true,
            "media_paused": false,
            "pulse_active_sink_inputs": 1,
            "audio_active": true,
            "active_url": "https://music.youtube.com/watch?v=1"
        });
        assert_eq!(
            mc.evaluate_browser_idle_stop_at(true, &resumed_in_novnc, Instant::now())
                .await,
            BrowserIdleAction::None
        );
        assert!(
            !ma_commands
                .lock()
                .await
                .iter()
                .any(|c| c == "player_queues/play_media")
        );

        ma_srv.abort();
        br_srv.abort();
    }

    #[tokio::test]
    async fn resolve_station_host_to_ip_passes_ip_and_resolves_hostname() {
        assert_eq!(resolve_station_host_to_ip("192.0.2.42").await, "192.0.2.42");
        let resolved = resolve_station_host_to_ip("localhost").await;
        assert!(
            resolved.parse::<std::net::IpAddr>().is_ok(),
            "expected localhost to resolve to an IP, got {resolved}"
        );
    }
}
