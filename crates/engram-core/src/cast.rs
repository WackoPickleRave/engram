use std::fs;
use std::io::Read;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CastResolution {
    #[serde(rename = "1080p")]
    R1080p,
    #[serde(rename = "720p")]
    R720p,
}

impl Default for CastResolution {
    fn default() -> Self {
        Self::R1080p
    }
}

impl CastResolution {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::R1080p => "1080p",
            Self::R720p => "720p",
        }
    }

    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1080p" | "1920x1080" | "fhd" => Some(Self::R1080p),
            "720p" | "1280x720" | "hd" => Some(Self::R720p),
            _ => None,
        }
    }

    pub fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::R1080p => (1920, 1080),
            Self::R720p => (1280, 720),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CastLatencyPreset {
    UltraLow,
    Balanced,
    Compatible,
}

impl Default for CastLatencyPreset {
    fn default() -> Self {
        Self::UltraLow
    }
}

impl CastLatencyPreset {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::UltraLow => "ultra_low",
            Self::Balanced => "balanced",
            Self::Compatible => "compatible",
        }
    }

    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ultra_low" | "ultra-low" | "low" | "min" => Some(Self::UltraLow),
            "balanced" | "medium" => Some(Self::Balanced),
            "compatible" | "compat" | "hls" => Some(Self::Compatible),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CastTransport {
    Auto,
    Fmp4,
    Hls,
}

impl Default for CastTransport {
    fn default() -> Self {
        Self::Auto
    }
}

impl CastTransport {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Fmp4 => "fmp4",
            Self::Hls => "hls",
        }
    }

    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "fmp4" | "mp4" => Some(Self::Fmp4),
            "hls" | "m3u8" => Some(Self::Hls),
            _ => None,
        }
    }

    pub fn resolve(&self, _preset: CastLatencyPreset) -> &'static str {
        match self {
            Self::Auto => "hls",
            Self::Fmp4 => "fmp4",
            Self::Hls => "hls",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CastAudioOutput {
    Station,
    Cast,
}

impl Default for CastAudioOutput {
    fn default() -> Self {
        Self::Station
    }
}

impl CastAudioOutput {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Station => "station",
            Self::Cast => "cast",
        }
    }

    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "station" => Some(Self::Station),
            "cast" => Some(Self::Cast),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UnifiedStreamSettings {
    pub resolution: CastResolution,
    pub fps: u16,
    pub latency_preset: CastLatencyPreset,
    pub transport: CastTransport,
    pub audio_output: CastAudioOutput,
    pub silent_audio_fallback: bool,
}

impl Default for UnifiedStreamSettings {
    fn default() -> Self {
        Self {
            resolution: CastResolution::R1080p,
            fps: 30,
            latency_preset: CastLatencyPreset::UltraLow,
            transport: CastTransport::Auto,
            audio_output: CastAudioOutput::Station,
            silent_audio_fallback: false,
        }
    }
}

impl UnifiedStreamSettings {
    pub fn validate(&self) -> Result<(), String> {
        if !(15..=60).contains(&self.fps) {
            return Err(format!("fps must be between 15 and 60 (got {})", self.fps));
        }
        Ok(())
    }

    pub fn resolved_transport(&self) -> &'static str {
        self.transport.resolve(self.latency_preset)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CastDeviceRecord {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub host: String,
    #[serde(default = "default_cast_port")]
    pub port: u16,
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub is_default: bool,
    pub created_at: String,
    #[serde(default)]
    pub last_seen_at: Option<String>,
}

fn default_cast_port() -> u16 {
    8009
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CastPersistentState {
    pub stream_settings: UnifiedStreamSettings,
    pub devices: Vec<CastDeviceRecord>,
}

#[derive(Debug, Clone, Default)]
pub struct CastSessionRuntime {
    pub active: bool,
    pub session_token: Option<String>,
    pub device: Option<CastDeviceRecord>,
    pub transport: String,
    pub resolution: CastResolution,
    pub fps: u16,
    pub latency_preset: CastLatencyPreset,
    pub audio_output: CastAudioOutput,
    pub silent_audio_fallback: bool,
    pub media_url: Option<String>,
    pub started_at_epoch_sec: Option<u64>,
    pub last_error: Option<String>,
}

impl CastSessionRuntime {
    pub fn uptime_sec(&self) -> u64 {
        if !self.active {
            return 0;
        }
        let Some(started) = self.started_at_epoch_sec else {
            return 0;
        };
        now_epoch_sec().saturating_sub(started)
    }

    pub fn to_public_json(&self) -> serde_json::Value {
        serde_json::json!({
            "active": self.active,
            "device": self.device,
            "transport": if self.active { Some(self.transport.as_str()) } else { None },
            "resolution": self.resolution.as_str(),
            "fps": self.fps,
            "latency_preset": self.latency_preset.as_str(),
            "audio_output": self.audio_output.as_str(),
            "silent_audio_fallback": self.silent_audio_fallback,
            "uptime_sec": self.uptime_sec(),
            "last_error": self.last_error,
        })
    }
}

pub struct CastStore {
    file_path: PathBuf,
    persistent: RwLock<CastPersistentState>,
    runtime: RwLock<CastSessionRuntime>,
    starting_token: RwLock<Option<String>>,
}

impl CastStore {
    pub fn load_or_default(file_path: PathBuf) -> Self {
        let persistent = match fs::read_to_string(&file_path) {
            Ok(raw) => serde_json::from_str::<CastPersistentState>(&raw).unwrap_or_default(),
            Err(_) => CastPersistentState::default(),
        };
        Self {
            file_path,
            persistent: RwLock::new(persistent),
            runtime: RwLock::new(CastSessionRuntime::default()),
            starting_token: RwLock::new(None),
        }
    }

    pub fn stream_settings(&self) -> UnifiedStreamSettings {
        self.persistent.read().unwrap().stream_settings.clone()
    }

    pub fn devices(&self) -> Vec<CastDeviceRecord> {
        self.persistent.read().unwrap().devices.clone()
    }

    pub fn persistent_snapshot(&self) -> CastPersistentState {
        self.persistent.read().unwrap().clone()
    }

    pub fn update_stream_settings(
        &self,
        settings: UnifiedStreamSettings,
    ) -> anyhow::Result<UnifiedStreamSettings> {
        settings
            .validate()
            .map_err(|e| anyhow::anyhow!(e))?;
        let snapshot = {
            let mut guard = self.persistent.write().unwrap();
            guard.stream_settings = settings.clone();
            guard.clone()
        };
        save_persistent_atomic(&self.file_path, &snapshot)?;
        Ok(settings)
    }

    pub fn upsert_device(
        &self,
        input: BindCastDeviceInput,
    ) -> anyhow::Result<CastDeviceRecord> {
        let ip = validate_rfc1918_ipv4(&input.host).map_err(|e| anyhow::anyhow!(e))?;
        let host_str = ip.to_string();
        let port = input.port.unwrap_or(8009);
        if port == 0 {
            anyhow::bail!("port must be between 1 and 65535");
        }
        let name = input.name.trim().to_string();
        if name.is_empty() {
            anyhow::bail!("device name must not be empty");
        }
        let now = Utc::now().to_rfc3339();
        let aliases: Vec<String> = input
            .aliases
            .into_iter()
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty())
            .collect();
        let uuid_clean = input
            .uuid
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty());
        let model_clean = input
            .model
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());

        let (record, snapshot) = {
            let mut guard = self.persistent.write().unwrap();
            let existing_idx = guard.devices.iter().position(|d| {
                if let Some(ref req_id) = input.id {
                    if !req_id.trim().is_empty() && d.id == req_id.trim() {
                        return true;
                    }
                }
                if let (Some(ref u1), Some(ref u2)) = (&uuid_clean, &d.uuid) {
                    if u1.eq_ignore_ascii_case(u2) {
                        return true;
                    }
                }
                d.host == host_str
            });

            let make_default = input.is_default.unwrap_or_else(|| guard.devices.is_empty());
            if make_default {
                for d in &mut guard.devices {
                    d.is_default = false;
                }
            }

            let record = if let Some(idx) = existing_idx {
                let d = &mut guard.devices[idx];
                d.name = name;
                d.aliases = aliases;
                d.host = host_str;
                d.port = port;
                if uuid_clean.is_some() {
                    d.uuid = uuid_clean;
                }
                if model_clean.is_some() {
                    d.model = model_clean;
                }
                if input.is_default.is_some() {
                    d.is_default = make_default;
                }
                d.last_seen_at = Some(now);
                d.clone()
            } else {
                let id = input
                    .id
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| uuid_clean.clone())
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                let rec = CastDeviceRecord {
                    id,
                    name,
                    aliases,
                    host: host_str,
                    port,
                    uuid: uuid_clean,
                    model: model_clean,
                    is_default: make_default,
                    created_at: now.clone(),
                    last_seen_at: Some(now),
                };
                guard.devices.push(rec.clone());
                rec
            };

            // Ensure at least one default if devices exist and none is default
            if !guard.devices.is_empty() && !guard.devices.iter().any(|d| d.is_default) {
                guard.devices[0].is_default = true;
            }
            let updated = guard
                .devices
                .iter()
                .find(|d| d.id == record.id)
                .cloned()
                .unwrap_or(record);
            (updated, guard.clone())
        };

        save_persistent_atomic(&self.file_path, &snapshot)?;
        Ok(record)
    }

    pub fn remove_device(&self, id_or_name: &str) -> anyhow::Result<bool> {
        let needle = id_or_name.trim();
        if needle.is_empty() {
            return Ok(false);
        }
        let needle_lower = needle.to_lowercase();
        let (removed, snapshot) = {
            let mut guard = self.persistent.write().unwrap();
            let before = guard.devices.len();
            guard.devices.retain(|d| {
                let matches = d.id.to_lowercase() == needle_lower
                    || d.name.to_lowercase() == needle_lower
                    || d.aliases
                        .iter()
                        .any(|a| a.trim().to_lowercase() == needle_lower);
                !matches
            });
            let removed = guard.devices.len() < before;
            if removed && !guard.devices.is_empty() && !guard.devices.iter().any(|d| d.is_default) {
                guard.devices[0].is_default = true;
            }
            (removed, guard.clone())
        };
        if removed {
            save_persistent_atomic(&self.file_path, &snapshot)?;
        }
        Ok(removed)
    }

    pub fn resolve_target_device(
        &self,
        device_query: Option<&str>,
        host_override: Option<&str>,
    ) -> Result<CastDeviceRecord, String> {
        let devices = self.devices();
        if let Some(q) = device_query.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(found) = resolve_device(&devices, Some(q)) {
                return Ok(found.clone());
            }
            if let Ok(ip) = validate_rfc1918_ipv4(q) {
                let now = Utc::now().to_rfc3339();
                return Ok(CastDeviceRecord {
                    id: format!("adhoc-{}", ip),
                    name: format!("Chromecast ({ip})"),
                    aliases: vec![],
                    host: ip.to_string(),
                    port: 8009,
                    uuid: None,
                    model: None,
                    is_default: false,
                    created_at: now,
                    last_seen_at: None,
                });
            }
            return Err(format!("cast_device_not_found: {q}"));
        }

        if let Some(h) = host_override.map(str::trim).filter(|s| !s.is_empty()) {
            let ip = validate_rfc1918_ipv4(h)?;
            if let Some(found) = devices.iter().find(|d| d.host == ip.to_string()) {
                return Ok(found.clone());
            }
            let now = Utc::now().to_rfc3339();
            return Ok(CastDeviceRecord {
                id: format!("adhoc-{}", ip),
                name: format!("Chromecast ({ip})"),
                aliases: vec![],
                host: ip.to_string(),
                port: 8009,
                uuid: None,
                model: None,
                is_default: false,
                created_at: now,
                last_seen_at: None,
            });
        }

        resolve_device(&devices, None)
            .cloned()
            .ok_or_else(|| "no_default_cast_device".to_string())
    }

    pub fn begin_session(
        &self,
        device: CastDeviceRecord,
        settings: &UnifiedStreamSettings,
        media_url: String,
        token: String,
    ) -> CastSessionRuntime {
        *self
            .starting_token
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(token.clone());
        let mut guard = self.runtime.write().unwrap_or_else(|e| e.into_inner());
        let next = CastSessionRuntime {
            active: true,
            session_token: Some(token),
            device: Some(device),
            transport: settings.resolved_transport().to_string(),
            resolution: settings.resolution,
            fps: settings.fps,
            latency_preset: settings.latency_preset,
            audio_output: settings.audio_output,
            silent_audio_fallback: settings.silent_audio_fallback,
            media_url: Some(media_url),
            started_at_epoch_sec: Some(now_epoch_sec()),
            last_error: None,
        };
        *guard = next.clone();
        next
    }

    pub fn is_starting(&self) -> bool {
        self.starting_token
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    pub fn finish_starting(&self, token: &str) {
        let mut guard = self
            .starting_token
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if guard.as_deref() == Some(token) {
            *guard = None;
        }
    }

    pub fn fail_session(&self, err: String) {
        let mut guard = self.runtime.write().unwrap_or_else(|e| e.into_inner());
        guard.active = false;
        guard.session_token = None;
        guard.last_error = Some(err);
    }

    pub fn fail_session_if_token(&self, expected_token: &str, err: String) {
        self.finish_starting(expected_token);
        let mut guard = self.runtime.write().unwrap_or_else(|e| e.into_inner());
        if guard.session_token.as_deref() == Some(expected_token) {
            guard.active = false;
            guard.session_token = None;
            guard.last_error = Some(err);
        }
    }

    pub fn stop_session(&self) {
        *self
            .starting_token
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
        let mut guard = self.runtime.write().unwrap_or_else(|e| e.into_inner());
        guard.active = false;
        guard.session_token = None;
        guard.media_url = None;
        guard.started_at_epoch_sec = None;
    }

    pub fn runtime_snapshot(&self) -> CastSessionRuntime {
        self.runtime.read().unwrap().clone()
    }

    pub fn verify_session_token(&self, candidate: &str) -> bool {
        let guard = self.runtime.read().unwrap();
        if !guard.active {
            return false;
        }
        let Some(ref expected) = guard.session_token else {
            return false;
        };
        constant_time_eq(expected, candidate)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct BindCastDeviceInput {
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub host: String,
    pub port: Option<u16>,
    pub uuid: Option<String>,
    pub model: Option<String>,
    pub is_default: Option<bool>,
}

fn save_persistent_atomic(path: &Path, state: &CastPersistentState) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(state)?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("browser_cast.json");
    let tmp_path = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".{file_name}.{}.tmp", Uuid::new_v4().simple()));

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp_path)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        fs::write(&tmp_path, &bytes)?;
    }

    fs::rename(&tmp_path, path)?;
    Ok(())
}

pub fn resolve_device<'a>(
    devices: &'a [CastDeviceRecord],
    query: Option<&str>,
) -> Option<&'a CastDeviceRecord> {
    let q = query.map(str::trim).filter(|s| !s.is_empty());
    let Some(needle) = q else {
        return devices
            .iter()
            .find(|d| d.is_default)
            .or_else(|| if devices.len() == 1 { devices.first() } else { None });
    };

    let needle_lower = needle.to_lowercase();
    devices.iter().find(|d| {
        d.id.to_lowercase() == needle_lower
            || d.name.to_lowercase() == needle_lower
            || d.aliases
                .iter()
                .any(|a| a.trim().to_lowercase() == needle_lower)
    })
}

pub fn validate_rfc1918_ipv4(raw: &str) -> Result<Ipv4Addr, String> {
    let trimmed = raw.trim();
    let ip: Ipv4Addr = trimmed
        .parse()
        .map_err(|_| format!("Invalid IPv4 address '{trimmed}': only RFC1918 LAN IPv4 is allowed"))?;
    let octets = ip.octets();
    let is_rfc1918 = octets[0] == 10
        || (octets[0] == 172 && (16..=31).contains(&octets[1]))
        || (octets[0] == 192 && octets[1] == 168);
    if !is_rfc1918 {
        return Err(format!(
            "IP {ip} is not in RFC1918 LAN ranges (10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16)"
        ));
    }
    Ok(ip)
}

pub fn validate_rfc1918_cidr24(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let (ip_part, prefix) = trimmed
        .split_once('/')
        .ok_or_else(|| format!("Invalid CIDR '{trimmed}': expected a.b.c.0/24"))?;
    if prefix != "24" {
        return Err(format!("Unsupported subnet prefix '/{prefix}': only /24 is allowed"));
    }
    let ip = validate_rfc1918_ipv4(ip_part)?;
    let o = ip.octets();
    Ok(format!("{}.{}.{}.0/24", o[0], o[1], o[2]))
}

pub fn generate_session_token() -> String {
    let mut buf = [0u8; 32];
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        if f.read_exact(&mut buf).is_ok() {
            return hex_encode(&buf);
        }
    }
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() || a.is_empty() {
        return false;
    }
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

pub fn is_valid_cast_hls_filename(name: &str) -> bool {
    if name.is_empty() || name.len() > 128 {
        return false;
    }
    if name.contains("..") || name.contains('/') || name.contains('\\') {
        return false;
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return false;
    }
    name.ends_with(".m3u8") || name.ends_with(".ts") || name.ends_with(".m4s")
}

fn now_epoch_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
