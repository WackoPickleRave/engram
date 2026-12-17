use crate::dsp::{
    generate_active_config, generate_bypass_config, CalibratedBand, MAX_LOUDNESS_LEVELING,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const DEFAULT_STATE_DIR: &str = "/data/camilladsp";
pub const DEFAULT_PRESET: &str = "yandexmidi";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalibrationState {
    pub version: u32,
    pub preset: String,
    pub calibrated_at: Option<String>,
    pub enabled: bool,
    #[serde(default)]
    pub loudness_leveling: u8,
    pub preamp_db: f64,
    pub mic_rms: f32,
    pub fb_rms: f32,
    pub convergence_sec: f64,
    pub bands: Vec<CalibratedBand>,
    pub last_error: Option<String>,
}

impl Default for CalibrationState {
    fn default() -> Self {
        Self {
            version: 1,
            preset: DEFAULT_PRESET.to_string(),
            calibrated_at: None,
            enabled: false,
            loudness_leveling: 0,
            preamp_db: 0.0,
            mic_rms: 0.0,
            fb_rms: 0.0,
            convergence_sec: 0.0,
            bands: Vec::new(),
            last_error: None,
        }
    }
}

impl CalibrationState {
    pub fn is_calibrated(&self) -> bool {
        self.calibrated_at.is_some() && !self.bands.is_empty()
    }

    pub fn effective_leveling(&self) -> u8 {
        self.loudness_leveling.min(MAX_LOUDNESS_LEVELING)
    }

    /// Generate active CamillaDSP YAML for the current state.
    /// When `ducking_bypass` is true, loudness leveling is temporarily suppressed so
    /// Pulsar's native Sendspin ducking retains its full attenuation depth.
    pub fn active_yaml(&self, ducking_bypass: bool) -> String {
        let leveling = if ducking_bypass {
            0
        } else {
            self.effective_leveling()
        };
        generate_active_config(
            self.is_calibrated() && self.enabled,
            &self.bands,
            self.preamp_db,
            leveling,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusResponse {
    pub available: bool,
    pub calibrated: bool,
    pub enabled: bool,
    pub calibrating: bool,
    pub calibrated_at: Option<String>,
    pub preamp_db: f64,
    pub bands: Vec<CalibratedBand>,
    #[serde(default)]
    pub loudness_leveling: u8,
    pub last_error: Option<String>,
    pub camilladsp_state: Option<String>,
}

impl StatusResponse {
    pub fn from_state(
        state: &CalibrationState,
        calibrating: bool,
        camilladsp_state: Option<String>,
    ) -> Self {
        Self {
            available: camilladsp_state.is_some(),
            calibrated: state.is_calibrated(),
            enabled: state.enabled,
            calibrating,
            calibrated_at: state.calibrated_at.clone(),
            preamp_db: state.preamp_db,
            bands: state.bands.clone(),
            loudness_leveling: state.effective_leveling(),
            last_error: state.last_error.clone(),
            camilladsp_state,
        }
    }
}

pub fn state_path(state_dir: &Path) -> PathBuf {
    state_dir.join("state.json")
}

pub fn bypass_path(state_dir: &Path) -> PathBuf {
    state_dir.join("bypass.yml")
}

pub fn calibrated_path(state_dir: &Path) -> PathBuf {
    state_dir.join("calibrated.yml")
}

pub fn config_path(state_dir: &Path) -> PathBuf {
    state_dir.join("config.yml")
}

/// Atomically write `data` to `path` via a temp file in the same directory + `sync_all` + `rename`.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;
    let pid = std::process::id();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}"));
    {
        let mut f = File::create(&tmp_path)
            .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
        f.write_all(data)
            .with_context(|| format!("failed to write {}", tmp_path.display()))?;
        f.sync_all()
            .with_context(|| format!("failed to sync {}", tmp_path.display()))?;
    }
    fs::rename(&tmp_path, path)
        .with_context(|| format!("failed to rename {} -> {}", tmp_path.display(), path.display()))?;
    Ok(())
}

pub fn load_state(state_dir: &Path) -> Result<CalibrationState> {
    let p = state_path(state_dir);
    if !p.exists() {
        return Ok(CalibrationState::default());
    }
    let raw = fs::read_to_string(&p)
        .with_context(|| format!("failed to read {}", p.display()))?;
    let state: CalibrationState = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {}", p.display()))?;
    Ok(state)
}

pub fn save_state(state_dir: &Path, state: &CalibrationState) -> Result<()> {
    let json = serde_json::to_string_pretty(state)?;
    atomic_write(&state_path(state_dir), json.as_bytes())
}

/// Persist `state.json`, `bypass.yml`, `calibrated.yml` (if calibrated), and active `config.yml`.
pub fn sync_configs(state_dir: &Path, state: &CalibrationState) -> Result<String> {
    let bypass_yaml = generate_bypass_config();
    atomic_write(&bypass_path(state_dir), bypass_yaml.as_bytes())?;

    if state.is_calibrated() {
        let cal_yaml = generate_active_config(
            true,
            &state.bands,
            state.preamp_db,
            state.effective_leveling(),
        );
        atomic_write(&calibrated_path(state_dir), cal_yaml.as_bytes())?;
    }

    let active_yaml = state.active_yaml(false);
    atomic_write(&config_path(state_dir), active_yaml.as_bytes())?;
    save_state(state_dir, state)?;
    Ok(active_yaml)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::{convert_bands, RawBand};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("room_cal_test_{name}_{ns}"))
    }

    #[test]
    fn state_roundtrip_and_toggle_persistence() {
        let dir = temp_dir("roundtrip");
        let bands = convert_bands(&[
            RawBand { min_freq_hz: 60.0, max_freq_hz: 100.0, gain_db: -3.5, filter_type: 0 },
            RawBand { min_freq_hz: 250.0, max_freq_hz: 400.0, gain_db: 2.2, filter_type: 0 },
        ]);
        let mut st = CalibrationState {
            version: 1,
            preset: DEFAULT_PRESET.to_string(),
            calibrated_at: Some("2026-12-03T00:00:00Z".to_string()),
            enabled: true,
            loudness_leveling: 0,
            preamp_db: -2.7,
            mic_rms: 0.06,
            fb_rms: 0.27,
            convergence_sec: 26.3,
            bands,
            last_error: None,
        };
        let active = sync_configs(&dir, &st).unwrap();
        assert!(active.contains("type: Limiter"));

        let loaded = load_state(&dir).unwrap();
        assert_eq!(loaded, st);

        // Toggle off with leveling = 0: bands preserved, config.yml becomes bypass
        st.enabled = false;
        let active_off = sync_configs(&dir, &st).unwrap();
        assert!(active_off.contains("pipeline: []"));
        let loaded_off = load_state(&dir).unwrap();
        assert!(!loaded_off.enabled);
        assert_eq!(loaded_off.bands.len(), 2);

        // Enable leveling independently while Room EQ is disabled
        st.loudness_leveling = 65;
        let active_lvl = sync_configs(&dir, &st).unwrap();
        assert!(active_lvl.contains("leveler_slow:"));
        assert!(active_lvl.contains("type: Limiter"));
        assert!(!active_lvl.contains("rc_band_0"));

        // Ducking bypass temporarily removes leveling without changing persisted state
        let ducked = st.active_yaml(true);
        assert!(ducked.contains("pipeline: []"));

        // Legacy state.json without `loudness_leveling` still deserializes with default 0
        let legacy_json = r#"{"version":1,"preset":"yandexmidi","calibrated_at":null,"enabled":false,"preamp_db":0.0,"mic_rms":0.0,"fb_rms":0.0,"convergence_sec":0.0,"bands":[],"last_error":null}"#;
        let legacy: CalibrationState = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.loudness_leveling, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_response_available_vs_calibrated_semantics() {
        let uncal = CalibrationState::default();
        let st_uncal_up = StatusResponse::from_state(&uncal, false, Some("Running".to_string()));
        assert!(st_uncal_up.available);
        assert!(!st_uncal_up.calibrated);

        let st_uncal_down = StatusResponse::from_state(&uncal, false, None);
        assert!(!st_uncal_down.available);
        assert!(!st_uncal_down.calibrated);

        let bands = convert_bands(&[
            RawBand { min_freq_hz: 60.0, max_freq_hz: 100.0, gain_db: -3.5, filter_type: 0 },
        ]);
        let cal = CalibrationState {
            calibrated_at: Some("2026-12-03T00:00:00Z".to_string()),
            enabled: true,
            bands,
            ..CalibrationState::default()
        };
        let st_cal_up = StatusResponse::from_state(&cal, false, Some("Running".to_string()));
        assert!(st_cal_up.available);
        assert!(st_cal_up.calibrated);
        assert!(st_cal_up.enabled);
    }
}
