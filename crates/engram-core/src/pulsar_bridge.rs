use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock as StdRwLock, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use engram_esphome::{
    ConnectedDeviceInfo, EntityMetadata, EntityState, EspHomeClient, EspHomeClientConfig,
    EspHomeEventHandler, LightCommandParams, NamedEntityState, VoiceStartRequest,
};
use serde::Deserialize;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, info, warn};

use crate::config::StationConfig;
use crate::dialogue::fsm::{DialogueFsm, StationBridge};
use crate::media_client::MediaClient;
use crate::state::{iso_utc, StateStore};

const BG_WORK_LED_EFFECT: &str = "Waves";
const BG_WORK_LED_SPEED: f32 = 1.50;

#[derive(Debug, Clone, PartialEq)]
struct LedPanelSnapshot {
    on: bool,
    effect: String,
    led_speed: f32,
}

#[derive(Debug, Default)]
struct BgLedOverlayState {
    active_workers: usize,
    voice_busy: bool,
    saved_panel: Option<LedPanelSnapshot>,
    overlay_applied: bool,
    panel_state_received: bool,
    led_speed_state_received: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct LedPatch {
    pub on: Option<bool>,
    pub brightness: Option<f32>,
    pub rgb: Option<[f32; 3]>,
    pub effect: Option<String>,
    pub led_speed: Option<f32>,
    pub music_visualization: Option<String>,
    pub voice_indication: Option<bool>,
}

#[derive(Debug)]
pub enum LedControlError {
    Offline,
    CommandFailed(String),
}

#[async_trait]
pub trait LedController: Send + Sync + 'static {
    async fn apply_led_patch(&self, patch: &LedPatch) -> Result<(), LedControlError>;
}

#[derive(Debug, Clone, Default)]
struct EntityKeyMap {
    panel: Option<u32>,
    led_speed: Option<u32>,
    follow_up_duration: Option<u32>,
    music_visualization: Option<u32>,
    illuminance: Option<u32>,
    voice_indication: Option<u32>,
    wake_sound: Option<u32>,
    microphones: Option<u32>,
    hardware_mic_mute: Option<u32>,
    media_player: Option<u32>,
}

fn normalize_entity_id(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_underscore = false;
    for ch in s.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

fn matches_entity(meta: &EntityMetadata, target: &str) -> bool {
    let obj = normalize_entity_id(meta.object_id());
    if !obj.is_empty() {
        return obj == target;
    }
    normalize_entity_id(meta.name()) == target
}

struct PulsarHandler {
    state_store: StateStore,
    media_client: Arc<MediaClient>,
    client_ref: Arc<StdRwLock<Option<Weak<EspHomeClient>>>>,
    fsm: Arc<RwLock<Option<Arc<DialogueFsm>>>>,
    entity_keys: Arc<StdRwLock<EntityKeyMap>>,
    last_wake_sound_sent: Arc<Mutex<Option<bool>>>,
    follow_up_duration_value: Arc<StdRwLock<Option<f32>>>,
    follow_up_duration_bounds: Arc<StdRwLock<Option<(f32, f32)>>>,
    follow_up_min_target: Arc<StdRwLock<f32>>,
    follow_up_sync_notify: Arc<tokio::sync::Notify>,
    last_media_player_state: StdRwLock<HashMap<u32, i32>>,
    last_announce_finished_at: Arc<StdRwLock<Option<Instant>>>,
    bg_led_overlay: Arc<Mutex<BgLedOverlayState>>,
}

#[async_trait]
impl EspHomeEventHandler for PulsarHandler {
    async fn on_connected(&self, info: ConnectedDeviceInfo) {
        let mut keys = EntityKeyMap::default();
        let mut effects: Option<Vec<String>> = None;
        let mut speed_bounds: Option<(f32, f32, f32)> = None;
        let mut music_viz_options: Option<Vec<String>> = None;

        for meta in info.entity_metas.values() {
            match meta {
                EntityMetadata::Light { key, effects: fx, .. }
                    if matches_entity(meta, "panel") =>
                {
                    keys.panel = Some(*key);
                    if !fx.is_empty() {
                        effects = Some(fx.clone());
                    }
                }
                EntityMetadata::Number {
                    key,
                    min_value,
                    max_value,
                    step,
                    ..
                } if matches_entity(meta, "led_speed") => {
                    keys.led_speed = Some(*key);
                    speed_bounds = Some((*min_value, *max_value, *step));
                }
                EntityMetadata::Number {
                    key,
                    min_value,
                    max_value,
                    ..
                } if matches_entity(meta, "follow_up_duration") => {
                    keys.follow_up_duration = Some(*key);
                    *self.follow_up_duration_bounds.write().unwrap() =
                        Some((*min_value, *max_value));
                }
                EntityMetadata::Select { key, options, .. }
                    if matches_entity(meta, "music_visualization") =>
                {
                    keys.music_visualization = Some(*key);
                    if !options.is_empty() {
                        music_viz_options = Some(options.clone());
                    }
                }
                EntityMetadata::Sensor { key, .. } if matches_entity(meta, "illuminance") => {
                    keys.illuminance = Some(*key);
                }
                EntityMetadata::Switch { key, .. } if matches_entity(meta, "voice_indication") => {
                    keys.voice_indication = Some(*key);
                }
                EntityMetadata::Switch { key, .. } if matches_entity(meta, "wake_sound") => {
                    keys.wake_sound = Some(*key);
                }
                EntityMetadata::Switch { key, .. } if matches_entity(meta, "microphones") => {
                    keys.microphones = Some(*key);
                }
                EntityMetadata::BinarySensor { key, .. }
                    if matches_entity(meta, "hardware_mic_mute") =>
                {
                    keys.hardware_mic_mute = Some(*key);
                }
                EntityMetadata::MediaPlayer { key, .. } if matches_entity(meta, "media_player") => {
                    keys.media_player = Some(*key);
                }
                _ => {}
            }
        }
        *self.entity_keys.write().unwrap() = keys.clone();
        if keys.follow_up_duration.is_some() {
            self.follow_up_sync_notify.notify_one();
        }
        {
            let mut last_wake_sound = self.last_wake_sound_sent.lock().await;
            *last_wake_sound = None;
            if let Some(wake_key) = keys.wake_sound {
                let client_opt = self
                    .client_ref
                    .read()
                    .unwrap()
                    .as_ref()
                    .and_then(Weak::upgrade);
                if let Some(client) = client_opt {
                    match client.send_switch_command(wake_key, true).await {
                        Ok(()) => {
                            *last_wake_sound = Some(true);
                            debug!(
                                "Synchronized Pulsar wake_sound=true on connect (key={wake_key})"
                            );
                        }
                        Err(err) => {
                            debug!(
                                "Failed to synchronize Pulsar wake_sound=true on connect: {err}"
                            );
                        }
                    }
                }
            }
        }

        {
            let mut ov = self.bg_led_overlay.lock().await;
            ov.panel_state_received = false;
            ov.led_speed_state_received = false;
        }
        self.state_store.update_station(|st| {
            st.connected = true;
            st.heartbeat_at = Some(iso_utc(None));
            st.native_api_status = "connected".to_string();
            st.last_error = None;
            st.vqe_status = "yandexmidi active".to_string();
            st.spotter_status = "local spotter active".to_string();
            st.sendspin_status = "available".to_string();
            st.entity_count = info.entity_count;
            st.voice_feature_flags = info.voice_feature_flags;
            st.led_panel.synced = false;
            st.led_panel.source = "live".to_string();
            if let Some(fx) = effects {
                st.led_panel.available_effects = fx;
            }
            if let Some((min_v, max_v, step_v)) = speed_bounds {
                st.led_panel.led_speed_min = min_v;
                st.led_panel.led_speed_max = max_v;
                if step_v > 0.0 {
                    st.led_panel.led_speed_step = step_v;
                }
            }
            if let Some(opts) = music_viz_options {
                st.led_panel.available_music_visualizations = opts;
            }
        });
        self.state_store.set_service_health(
            "pulsar",
            "ok",
            format!(
                "Connected via ESPHome Native API ({} entities)",
                info.entity_count
            ),
        );
    }

    async fn on_disconnected(&self, expected: bool, error: Option<String>) {
        *self.last_wake_sound_sent.lock().await = None;
        {
            let mut ov = self.bg_led_overlay.lock().await;
            ov.overlay_applied = false;
            ov.panel_state_received = false;
            ov.led_speed_state_received = false;
        }
        self.state_store.update_station(|st| {
            st.connected = false;
            st.native_api_status = if expected {
                "disconnected".to_string()
            } else {
                "reconnecting".to_string()
            };
            if let Some(err) = &error {
                st.last_error = Some(err.clone());
            }
            st.led_panel.synced = false;
            st.led_panel.source = "offline".to_string();
        });
        if !expected {
            let detail = error.unwrap_or_else(|| "Unexpected API disconnect".to_string());
            self.state_store.set_service_health("pulsar", "offline", detail);
        }
    }

    async fn on_typed_entity_state(&self, update: EntityState) {
        let keys = self.entity_keys.read().unwrap().clone();
        match update {
            EntityState::LightState {
                key,
                state,
                brightness,
                color_brightness,
                red,
                green,
                blue,
                effect,
            } if Some(key) == keys.panel => {
                let should_sync = {
                    let mut ov = self.bg_led_overlay.lock().await;
                    ov.panel_state_received = true;
                    let ready = keys.led_speed.is_none() || ov.led_speed_state_received;
                    let became_synced = ready && !self.state_store.led_panel_snapshot(None).synced;
                    self.state_store.update_station(|st| {
                        if ready {
                            st.led_panel.synced = true;
                            st.led_panel.source = "live".to_string();
                        }
                        st.led_panel.on = state;
                        st.led_panel.brightness = brightness;
                        st.led_panel.color_brightness = color_brightness;
                        st.led_panel.rgb = [red, green, blue];
                        if !effect.is_empty() {
                            st.led_panel.effect = effect;
                        }
                    });
                    became_synced && (ov.active_workers > 0 || ov.saved_panel.is_some())
                };
                if should_sync {
                    if let Some(f) = self.fsm.read().await.clone() {
                        tokio::spawn(async move {
                            f.sync_background_work_led().await;
                        });
                    }
                }
            }
            EntityState::NumberState {
                key,
                state,
                missing_state,
            } if Some(key) == keys.led_speed => {
                let should_sync = {
                    let mut ov = self.bg_led_overlay.lock().await;
                    ov.led_speed_state_received = true;
                    let ready = ov.panel_state_received;
                    let became_synced = ready && !self.state_store.led_panel_snapshot(None).synced;
                    self.state_store.update_station(|st| {
                        if !missing_state {
                            st.led_panel.led_speed = state;
                        }
                        if ready {
                            st.led_panel.synced = true;
                            st.led_panel.source = "live".to_string();
                        }
                    });
                    became_synced && (ov.active_workers > 0 || ov.saved_panel.is_some())
                };
                if should_sync {
                    if let Some(f) = self.fsm.read().await.clone() {
                        tokio::spawn(async move {
                            f.sync_background_work_led().await;
                        });
                    }
                }
            }
            EntityState::NumberState {
                key,
                state,
                missing_state,
            } if Some(key) == keys.follow_up_duration && !missing_state => {
                *self.follow_up_duration_value.write().unwrap() = Some(state);
                let min_target = *self.follow_up_min_target.read().unwrap();
                if state < min_target {
                    self.follow_up_sync_notify.notify_one();
                }
            }
            EntityState::SelectState {
                key,
                state,
                missing_state,
            } if Some(key) == keys.music_visualization && !missing_state => {
                self.state_store.update_station(|st| {
                    st.led_panel.music_visualization = state;
                });
            }
            EntityState::SensorState {
                key,
                state,
                missing_state,
            } if Some(key) == keys.illuminance && !missing_state => {
                self.state_store.update_station(|st| {
                    st.led_panel.illuminance_lx = Some(state);
                });
            }
            EntityState::SwitchState { key, state } if Some(key) == keys.voice_indication => {
                self.state_store.update_station(|st| {
                    st.led_panel.voice_indication = state;
                });
            }
            EntityState::SwitchState { key, state } if Some(key) == keys.microphones => {
                let muted = !state;
                self.state_store.update_station(|st| {
                    st.mic_muted = muted;
                    st.led_state = if muted {
                        "red_muted".to_string()
                    } else if st.led_state == "red_muted" {
                        "idle".to_string()
                    } else {
                        st.led_state.clone()
                    };
                });
                if !muted {
                    if let Some(f) = self.fsm.read().await.clone() {
                        tokio::spawn(async move {
                            f.sync_background_work_led().await;
                        });
                    }
                }
            }
            EntityState::BinarySensorState {
                key,
                state,
                missing_state,
            } if Some(key) == keys.hardware_mic_mute && !missing_state => {
                self.state_store.update_station(|st| {
                    st.mic_muted = state;
                    st.led_state = if state {
                        "red_muted".to_string()
                    } else if st.led_state == "red_muted" {
                        "idle".to_string()
                    } else {
                        st.led_state.clone()
                    };
                });
                if !state {
                    if let Some(f) = self.fsm.read().await.clone() {
                        tokio::spawn(async move {
                            f.sync_background_work_led().await;
                        });
                    }
                }
            }
            EntityState::MediaPlayerState {
                key,
                state,
                volume,
                muted: _,
            } if Some(key) == keys.media_player => {
                // ESPHome MediaPlayerState:
                // IDLE = 1, PLAYING = 2, PAUSED = 3, ANNOUNCING = 4
                // Preserve the last non-announcing playback state so transient ANNOUNCING (4)
                // frames do not mask PLAYING (2) -> IDLE (1) / PAUSED (3) transitions.
                let prev_state = if state == 4 {
                    self.last_media_player_state
                        .read()
                        .unwrap()
                        .get(&key)
                        .copied()
                } else {
                    let mut map = self.last_media_player_state.write().unwrap();
                    map.insert(key, state)
                };
                let playing = state == 2;
                self.state_store.update_station(|st| {
                    st.led_panel.volume = Some(volume);
                    st.led_panel.media_playing = playing;
                });
                if prev_state != Some(2) && state == 2 {
                    self.media_client.clear_internal_ma_stop();
                }
                const ANNOUNCE_COOLDOWN: Duration = Duration::from_secs(2);
                const INTERNAL_MA_STOP_WINDOW: Duration = Duration::from_secs(3);
                const RECENT_STREAM_END_MAX_AGE_SEC: f64 = 5.0;
                let in_cooldown = self
                    .last_announce_finished_at
                    .read()
                    .unwrap()
                    .is_some_and(|t| t.elapsed() < ANNOUNCE_COOLDOWN);
                let suppressed = self.media_client.is_ducking_active()
                    || self.state_store.is_announce_or_ducking_active()
                    || in_cooldown;
                // Pulsar emits:
                // - PLAYING (2) -> PAUSED (3) for HA GStreamer media channel pauses
                // - PLAYING (2) -> IDLE (1) when Sendspin stops/pauses (e.g. local "Алиса стоп" /
                //   "стоп" / "пауза" on the Station -> Sendspin Transport::Pause -> MA stream stop).
                // Sendspin never transitions 2 -> 1 for announcements or voice ducking (those emit
                // state 4 and duck via software gain), so 2 -> 1 is gated by internal MA stop
                // tracking and recent browser-stream evidence instead of announce/dialogue cooldown.
                let should_sync_pause = if prev_state == Some(2) && state == 3 {
                    !suppressed
                } else if prev_state == Some(2) && state == 1 {
                    !self
                        .media_client
                        .is_recent_internal_ma_stop(INTERNAL_MA_STOP_WINDOW)
                } else {
                    false
                };
                if should_sync_pause {
                    let mc = Arc::clone(&self.media_client);
                    let store = self.state_store.clone();
                    let is_sendspin_idle = state == 1;
                    tokio::spawn(async move {
                        let (br_ok, br_data) = mc.probe_browser_bridge().await;
                        if !br_ok {
                            return;
                        }
                        let cast_only_audio = br_data
                            .get("cast_active")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                            && br_data
                                .get("cast_audio_output")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .eq_ignore_ascii_case("cast");
                        if cast_only_audio {
                            return;
                        }
                        let streaming = br_data
                            .get("streaming")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let recent_stream_ended = br_data
                            .get("last_stream_ended_age_sec")
                            .and_then(|v| v.as_f64())
                            .is_some_and(|age| {
                                age.is_finite() && (0.0..=RECENT_STREAM_END_MAX_AGE_SEC).contains(&age)
                            });
                        let bridge_reports_ended_age =
                            br_data.get("last_stream_ended_age_sec").is_some();
                        let was_browser_stream = if streaming || recent_stream_ended {
                            true
                        } else if is_sendspin_idle && !bridge_reports_ended_age {
                            mc.is_ma_player_last_media_browser_stream().await
                        } else {
                            false
                        };
                        let media_paused = br_data.get("media_paused").and_then(|v| v.as_bool());
                        let audio_active = br_data.get("audio_active").and_then(|v| v.as_bool());
                        let pulse_active = br_data
                            .get("pulse_active_sink_inputs")
                            .and_then(|v| v.as_u64())
                            .is_some_and(|n| n > 0);
                        let browser_playing = media_paused == Some(false)
                            || audio_active == Some(true)
                            || pulse_active;
                        if was_browser_stream && browser_playing {
                            info!(
                                "Station media player transitioned PLAYING -> {} while browser stream was active; pausing browser media",
                                if is_sendspin_idle { "IDLE" } else { "PAUSED" }
                            );
                            let paused_ok = mc.control_browser_bridge("pause").await;
                            mc.set_paused_by_station(paused_ok);
                            if paused_ok {
                                store.update_media(|m| {
                                    m.playback_state = "paused".to_string();
                                    m.browser_streaming = false;
                                });
                            }
                        } else {
                            mc.set_paused_by_station(false);
                        }
                    });
                } else if state == 2 && matches!(prev_state, Some(3) | Some(1)) {
                    let allow_resume = if prev_state == Some(3) {
                        !suppressed
                    } else {
                        !self.media_client.is_ducking_active()
                            && !self.state_store.is_announce_or_ducking_active()
                    };
                    if allow_resume && self.media_client.take_paused_by_station() {
                        let mc = Arc::clone(&self.media_client);
                        let store = self.state_store.clone();
                        tokio::spawn(async move {
                            let (br_ok, br_data) = mc.probe_browser_bridge().await;
                            let streaming = br_ok
                                && br_data
                                    .get("streaming")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                            let media_paused =
                                br_data.get("media_paused").and_then(|v| v.as_bool());
                            if streaming && media_paused == Some(true) {
                                info!(
                                    "Station media player resumed while browser was paused by station; resuming browser media"
                                );
                                if mc.control_browser_bridge("resume").await {
                                    store.update_media(|m| {
                                        m.playback_state = "playing".to_string();
                                        m.browser_streaming = true;
                                    });
                                }
                            }
                        });
                    }
                }
            }
            _ => {}
        }
    }

    async fn on_entity_state(&self, update: NamedEntityState) {
        let lower = update.name.to_lowercase();
        if lower.contains("mute") {
            let keys = self.entity_keys.read().unwrap().clone();
            if Some(update.key) == keys.hardware_mic_mute || Some(update.key) == keys.microphones {
                return;
            }
            if let Some(val) = update.bool_state {
                self.state_store.update_station(|st| {
                    st.mic_muted = val;
                    st.led_state = if val {
                        "red_muted".to_string()
                    } else if st.led_state == "red_muted" {
                        "idle".to_string()
                    } else {
                        st.led_state.clone()
                    };
                });
            }
        } else if lower.contains("button") {
            let label = if update.name.is_empty() {
                "button".to_string()
            } else {
                lower
            };
            self.state_store.update_station(|st| {
                st.last_button_event = Some(format!("{label} ({})", iso_utc(None)));
            });
        }
    }

    async fn on_voice_start(&self, req: VoiceStartRequest) -> Option<u32> {
        let is_wake_word = req
            .wake_word_phrase
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        self.state_store.update_station(|st| {
            st.led_state = "listening".to_string();
            st.heartbeat_at = Some(iso_utc(None));
        });
        self.state_store.update_media(|m| m.ducking_active = true);
        self.media_client.spawn_set_ducking(true);
        let fsm = self.fsm.read().await.clone();
        if let Some(f) = fsm {
            f.handle_wake_or_start(is_wake_word).await
        } else {
            Some(0)
        }
    }

    async fn on_voice_stop(&self, abort: bool) {
        let fsm = self.fsm.read().await.clone();
        if let Some(f) = fsm {
            f.handle_stop(abort).await;
        }
    }

    async fn on_voice_audio(&self, data: Vec<u8>) {
        let fsm = self.fsm.read().await.clone();
        if let Some(f) = fsm {
            f.handle_audio_frame(&data).await;
        }
    }

    async fn on_announce_finished(&self, _success: bool) {
        *self.last_announce_finished_at.write().unwrap() = Some(Instant::now());
        self.state_store.update_station(|st| {
            st.announce_status = "idle".to_string();
        });
    }
}

pub struct PulsarBridge {
    config: StationConfig,
    state_store: StateStore,
    media_client: Arc<MediaClient>,
    client: Arc<EspHomeClient>,
    fsm_slot: Arc<RwLock<Option<Arc<DialogueFsm>>>>,
    entity_keys: Arc<StdRwLock<EntityKeyMap>>,
    last_wake_sound_sent: Arc<Mutex<Option<bool>>>,
    follow_up_duration_value: Arc<StdRwLock<Option<f32>>>,
    follow_up_duration_bounds: Arc<StdRwLock<Option<(f32, f32)>>>,
    follow_up_min_target: Arc<StdRwLock<f32>>,
    follow_up_sync_notify: Arc<tokio::sync::Notify>,
    announce_seq: AtomicU64,
    last_announce_finished_at: Arc<StdRwLock<Option<Instant>>>,
    bg_led_overlay: Arc<Mutex<BgLedOverlayState>>,
}

impl PulsarBridge {
    pub fn new(
        config: StationConfig,
        state_store: StateStore,
        media_client: Arc<MediaClient>,
    ) -> Arc<Self> {
        let fsm_slot = Arc::new(RwLock::new(None));
        let entity_keys = Arc::new(StdRwLock::new(EntityKeyMap::default()));
        let last_wake_sound_sent = Arc::new(Mutex::new(None));
        let client_ref = Arc::new(StdRwLock::new(None));
        let follow_up_duration_value = Arc::new(StdRwLock::new(None));
        let follow_up_duration_bounds = Arc::new(StdRwLock::new(None));
        let follow_up_min_target = Arc::new(StdRwLock::new(8.0_f32));
        let follow_up_sync_notify = Arc::new(tokio::sync::Notify::new());
        let last_announce_finished_at = Arc::new(StdRwLock::new(None));
        let bg_led_overlay = Arc::new(Mutex::new(BgLedOverlayState::default()));
        let handler = Arc::new(PulsarHandler {
            state_store: state_store.clone(),
            media_client: Arc::clone(&media_client),
            client_ref: Arc::clone(&client_ref),
            fsm: Arc::clone(&fsm_slot),
            entity_keys: Arc::clone(&entity_keys),
            last_wake_sound_sent: Arc::clone(&last_wake_sound_sent),
            follow_up_duration_value: Arc::clone(&follow_up_duration_value),
            follow_up_duration_bounds: Arc::clone(&follow_up_duration_bounds),
            follow_up_min_target: Arc::clone(&follow_up_min_target),
            follow_up_sync_notify: Arc::clone(&follow_up_sync_notify),
            last_media_player_state: StdRwLock::new(HashMap::new()),
            last_announce_finished_at: Arc::clone(&last_announce_finished_at),
            bg_led_overlay: Arc::clone(&bg_led_overlay),
        });
        let is_configured = config.is_configured();
        let esphome_cfg = EspHomeClientConfig {
            host: if is_configured {
                config.ip.expose().trim().to_string()
            } else {
                String::new()
            },
            port: config.esphome_port,
            noise_psk: (!config.noise_psk.is_empty())
                .then(|| config.noise_psk.expose().trim().to_string()),
            client_info: "engram-core".to_string(),
            reconnect_min_sec: config.reconnect_min_sec,
            reconnect_max_sec: config.reconnect_max_sec,
            keepalive_interval_sec: 20.0,
            mock_mode: config.mock_mode,
        };
        let client = Arc::new(EspHomeClient::new(esphome_cfg, handler));
        *client_ref.write().unwrap() = Some(Arc::downgrade(&client));
        Arc::new(Self {
            config,
            state_store,
            media_client,
            client,
            fsm_slot,
            entity_keys,
            last_wake_sound_sent,
            follow_up_duration_value,
            follow_up_duration_bounds,
            follow_up_min_target,
            follow_up_sync_notify,
            announce_seq: AtomicU64::new(0),
            last_announce_finished_at,
            bg_led_overlay,
        })
    }

    pub async fn ensure_follow_up_duration(&self, min_seconds: f32) {
        *self.follow_up_min_target.write().unwrap() = min_seconds;
        sync_follow_up_duration_inner(
            &self.client,
            &self.entity_keys,
            &self.follow_up_duration_value,
            &self.follow_up_duration_bounds,
            min_seconds,
        )
        .await;
    }

    async fn current_fsm_turn_seq(&self) -> Option<u64> {
        self.fsm_slot.read().await.as_ref().map(|f| f.turn_seq())
    }

    pub async fn attach_fsm(&self, fsm: Arc<DialogueFsm>) {
        *self.fsm_slot.write().await = Some(fsm);
    }

    pub async fn start(&self) {
        if !self.config.is_configured() {
            let mode = if self.config.mock_mode {
                "mock"
            } else {
                "unconfigured"
            };
            let err = if self.config.mock_mode {
                "Running in mock mode (ENGRAM_STATION_MOCK=1)"
            } else {
                "STATION_IP not configured (placeholder or empty)"
            };
            self.state_store.update_station(|st| {
                st.connected = false;
                st.mode = mode.to_string();
                st.native_api_status = "disconnected".to_string();
                st.last_error = Some(err.to_string());
                st.led_panel.synced = self.config.mock_mode;
                st.led_panel.source = if self.config.mock_mode {
                    "mock".to_string()
                } else {
                    "offline".to_string()
                };
            });
            self.state_store.set_service_health(
                "pulsar",
                if self.config.mock_mode {
                    "mock"
                } else {
                    "offline"
                },
                err,
            );
            info!("PulsarBridge started in {mode} mode (no live Station connection).");
            return;
        }
        self.state_store.update_station(|st| {
            st.mode = "live".to_string();
            st.native_api_status = "connecting".to_string();
        });
        let client = Arc::clone(&self.client);
        let entity_keys = Arc::clone(&self.entity_keys);
        let follow_up_duration_value = Arc::clone(&self.follow_up_duration_value);
        let follow_up_duration_bounds = Arc::clone(&self.follow_up_duration_bounds);
        let follow_up_min_target = Arc::clone(&self.follow_up_min_target);
        let notify = Arc::clone(&self.follow_up_sync_notify);
        tokio::spawn(async move {
            loop {
                notify.notified().await;
                let target = *follow_up_min_target.read().unwrap();
                sync_follow_up_duration_inner(
                    &client,
                    &entity_keys,
                    &follow_up_duration_value,
                    &follow_up_duration_bounds,
                    target,
                )
                .await;
            }
        });
        self.client.start().await;
    }

    async fn set_wake_sound_inner(&self, enabled: bool, force: bool) {
        if !self.client.is_connected() {
            return;
        }
        let Some(key) = self.entity_keys.read().unwrap().wake_sound else {
            return;
        };
        let mut last = self.last_wake_sound_sent.lock().await;
        if !force && *last == Some(enabled) {
            return;
        }
        match self.client.send_switch_command(key, enabled).await {
            Ok(()) => {
                *last = Some(enabled);
                debug!("Set Pulsar wake_sound={enabled} (key={key})");
            }
            Err(err) => {
                debug!("set_wake_sound({enabled}) skipped: {err}");
            }
        }
    }

    async fn send_overlay_led_patch(
        &self,
        on: Option<bool>,
        effect: Option<String>,
        led_speed: Option<f32>,
    ) -> Result<(), LedControlError> {
        if self.config.mock_mode {
            self.state_store.update_station(|st| {
                st.led_panel.synced = true;
                st.led_panel.source = "mock".to_string();
                if let Some(v) = on {
                    st.led_panel.on = v;
                }
                if let Some(fx) = &effect {
                    st.led_panel.effect = fx.clone();
                }
                if let Some(sp) = led_speed {
                    st.led_panel.led_speed = sp;
                }
            });
            return Ok(());
        }

        if !self.client.is_connected() {
            return Err(LedControlError::Offline);
        }

        let keys = self.entity_keys.read().unwrap().clone();
        if on.is_some() || effect.is_some() {
            let Some(panel_key) = keys.panel else {
                return Err(LedControlError::CommandFailed(
                    "panel entity key not discovered".to_string(),
                ));
            };
            let params = LightCommandParams {
                key: panel_key,
                state: on,
                brightness: None,
                rgb: None,
                color_brightness: None,
                effect: effect.clone(),
            };
            self.client
                .send_light_command(&params)
                .await
                .map_err(|e| LedControlError::CommandFailed(e.to_string()))?;
        }

        if let Some(speed) = led_speed {
            if let Some(speed_key) = keys.led_speed {
                self.client
                    .send_number_command(speed_key, speed)
                    .await
                    .map_err(|e| LedControlError::CommandFailed(e.to_string()))?;
            }
        }

        self.state_store.update_station(|st| {
            if let Some(v) = on {
                st.led_panel.on = v;
            }
            if let Some(fx) = &effect {
                st.led_panel.effect = fx.clone();
            }
            if let Some(sp) = led_speed {
                st.led_panel.led_speed = sp;
            }
        });
        Ok(())
    }

    /// Synchronize Station 2 background-work LED overlay (`Waves` at `led_speed=1.50`).
    /// Snapshots the pre-worker LED state once on `0 -> 1` active workers, applies the overlay
    /// only when idle and not `red_muted`, pauses it cleanly during voice interaction, and
    /// restores the snapshot when active worker count returns to `0`.
    pub async fn sync_background_work_led(&self, active_workers: usize, voice_busy: bool) {
        let mut ov = self.bg_led_overlay.lock().await;
        let panel = self.state_store.led_panel_snapshot(None);
        let is_red_muted = panel.mic_muted || panel.voice_state == "red_muted";

        ov.active_workers = active_workers;
        ov.voice_busy = voice_busy;

        if !self.config.mock_mode && !panel.synced {
            return;
        }

        if active_workers > 0 && ov.saved_panel.is_none() {
            ov.saved_panel = Some(LedPanelSnapshot {
                on: panel.on,
                effect: panel.effect.clone(),
                led_speed: panel.led_speed,
            });
        }

        let want_overlay = active_workers > 0 && !voice_busy && !is_red_muted;
        if want_overlay && !ov.overlay_applied {
            let effect_name = if panel.available_effects.is_empty() {
                Some(BG_WORK_LED_EFFECT.to_string())
            } else {
                panel
                    .available_effects
                    .iter()
                    .find(|fx| fx.eq_ignore_ascii_case(BG_WORK_LED_EFFECT))
                    .cloned()
            };
            let Some(fx) = effect_name else {
                debug!("Station LED available_effects does not include '{BG_WORK_LED_EFFECT}'; skipping background-work overlay");
                return;
            };
            match self
                .send_overlay_led_patch(Some(true), Some(fx.clone()), Some(BG_WORK_LED_SPEED))
                .await
            {
                Ok(()) => {
                    ov.overlay_applied = true;
                    info!(
                        active_workers,
                        effect = %fx,
                        led_speed = BG_WORK_LED_SPEED,
                        "Activated Station 2 background-work LED overlay"
                    );
                }
                Err(LedControlError::Offline) => {
                    debug!("Station 2 offline; deferring background-work LED overlay");
                }
                Err(LedControlError::CommandFailed(err)) => {
                    debug!("Failed to activate background-work LED overlay: {err}");
                }
            }
        } else if !want_overlay
            && (ov.overlay_applied || (active_workers == 0 && ov.saved_panel.is_some()))
        {
            if is_red_muted {
                // Keep overlay_applied + saved_panel intact while muted so we never write LED
                // commands over red_muted and still restore cleanly once unmuted.
                return;
            }
            if let Some(snap) = ov.saved_panel.clone() {
                let effect_opt = (!snap.effect.is_empty()).then_some(snap.effect.clone());
                match self
                    .send_overlay_led_patch(Some(snap.on), effect_opt, Some(snap.led_speed))
                    .await
                {
                    Ok(()) => {
                        ov.overlay_applied = false;
                        if active_workers == 0 {
                            ov.saved_panel = None;
                        }
                        info!(
                            active_workers,
                            voice_busy,
                            on = snap.on,
                            effect = %snap.effect,
                            led_speed = snap.led_speed,
                            "Restored Station 2 LED panel from background-work overlay"
                        );
                    }
                    Err(err) => {
                        debug!("Restore of Station 2 LED panel skipped: {err:?}");
                    }
                }
            } else {
                ov.overlay_applied = false;
            }
        }
    }

    pub async fn stop(&self) {
        self.sync_background_work_led(0, false).await;
        self.set_wake_sound_inner(true, true).await;
        self.client.stop().await;
    }
}

async fn sync_follow_up_duration_inner(
    client: &EspHomeClient,
    entity_keys: &StdRwLock<EntityKeyMap>,
    value_slot: &StdRwLock<Option<f32>>,
    bounds_slot: &StdRwLock<Option<(f32, f32)>>,
    min_seconds: f32,
) {
    let Some(key) = entity_keys.read().unwrap().follow_up_duration else {
        tracing::debug!("Pulsar follow_up_duration entity not discovered; skipping sync");
        return;
    };
    let current = *value_slot.read().unwrap();
    if current.is_some_and(|v| v >= min_seconds) {
        return;
    }
    let target = if let Some((min_v, max_v)) = *bounds_slot.read().unwrap() {
        min_seconds.clamp(min_v, max_v.max(min_v))
    } else {
        min_seconds
    };
    match client.send_number_command(key, target).await {
        Ok(()) => {
            *value_slot.write().unwrap() = Some(target);
            tracing::info!("Synced Pulsar follow_up_duration to {target}s");
        }
        Err(err) => {
            tracing::debug!("Failed to sync Pulsar follow_up_duration to {target}s: {err}");
        }
    }
}

#[async_trait]
impl LedController for PulsarBridge {
    async fn apply_led_patch(&self, patch: &LedPatch) -> Result<(), LedControlError> {
        if self.config.mock_mode {
            self.state_store.update_station(|st| {
                st.led_panel.synced = true;
                st.led_panel.source = "mock".to_string();
                if let Some(on) = patch.on {
                    st.led_panel.on = on;
                }
                if let Some(b) = patch.brightness {
                    st.led_panel.brightness = b;
                }
                if let Some(rgb) = patch.rgb {
                    st.led_panel.rgb = rgb;
                    st.led_panel.color_brightness = 1.0;
                }
                if let Some(fx) = &patch.effect {
                    st.led_panel.effect = fx.clone();
                }
                if let Some(sp) = patch.led_speed {
                    st.led_panel.led_speed = sp;
                }
                if let Some(mv) = &patch.music_visualization {
                    st.led_panel.music_visualization = mv.clone();
                }
                if let Some(vi) = patch.voice_indication {
                    st.led_panel.voice_indication = vi;
                }
            });
            let mut ov = self.bg_led_overlay.lock().await;
            if let Some(ref mut snap) = ov.saved_panel {
                if let Some(on) = patch.on {
                    snap.on = on;
                }
                if let Some(ref fx) = patch.effect {
                    snap.effect = fx.clone();
                }
                if let Some(sp) = patch.led_speed {
                    snap.led_speed = sp;
                }
            }
            return Ok(());
        }

        if !self.client.is_connected() {
            return Err(LedControlError::Offline);
        }

        let keys = self.entity_keys.read().unwrap().clone();
        if patch.on.is_some()
            || patch.brightness.is_some()
            || patch.rgb.is_some()
            || patch.effect.is_some()
        {
            let Some(panel_key) = keys.panel else {
                return Err(LedControlError::CommandFailed(
                    "panel entity key not discovered".to_string(),
                ));
            };
            let params = LightCommandParams {
                key: panel_key,
                state: patch.on,
                brightness: patch.brightness,
                rgb: patch.rgb,
                color_brightness: patch.rgb.map(|_| 1.0),
                effect: patch.effect.clone(),
            };
            self.client
                .send_light_command(&params)
                .await
                .map_err(|e| LedControlError::CommandFailed(e.to_string()))?;
        }

        if let Some(speed) = patch.led_speed {
            let Some(speed_key) = keys.led_speed else {
                return Err(LedControlError::CommandFailed(
                    "led_speed entity key not discovered".to_string(),
                ));
            };
            self.client
                .send_number_command(speed_key, speed)
                .await
                .map_err(|e| LedControlError::CommandFailed(e.to_string()))?;
        }

        if let Some(mv) = &patch.music_visualization {
            let Some(mv_key) = keys.music_visualization else {
                return Err(LedControlError::CommandFailed(
                    "music_visualization entity key not discovered".to_string(),
                ));
            };
            self.client
                .send_select_command(mv_key, mv)
                .await
                .map_err(|e| LedControlError::CommandFailed(e.to_string()))?;
        }

        if let Some(vi) = patch.voice_indication {
            let Some(vi_key) = keys.voice_indication else {
                return Err(LedControlError::CommandFailed(
                    "voice_indication entity key not discovered".to_string(),
                ));
            };
            self.client
                .send_switch_command(vi_key, vi)
                .await
                .map_err(|e| LedControlError::CommandFailed(e.to_string()))?;
        }

        self.state_store.update_station(|st| {
            if let Some(on) = patch.on {
                st.led_panel.on = on;
            }
            if let Some(b) = patch.brightness {
                st.led_panel.brightness = b;
            }
            if let Some(rgb) = patch.rgb {
                st.led_panel.rgb = rgb;
                st.led_panel.color_brightness = 1.0;
            }
            if let Some(fx) = &patch.effect {
                st.led_panel.effect = fx.clone();
            }
            if let Some(sp) = patch.led_speed {
                st.led_panel.led_speed = sp;
            }
            if let Some(mv) = &patch.music_visualization {
                st.led_panel.music_visualization = mv.clone();
            }
            if let Some(vi) = patch.voice_indication {
                st.led_panel.voice_indication = vi;
            }
        });

        let mut ov = self.bg_led_overlay.lock().await;
        if let Some(ref mut snap) = ov.saved_panel {
            if let Some(on) = patch.on {
                snap.on = on;
            }
            if let Some(ref fx) = patch.effect {
                snap.effect = fx.clone();
            }
            if let Some(sp) = patch.led_speed {
                snap.led_speed = sp;
            }
        }

        Ok(())
    }
}

#[async_trait]
impl StationBridge for PulsarBridge {
    async fn send_run_start(&self) {
        if let Err(err) = self.client.send_run_start().await {
            debug!("send_run_start skipped: {err}");
        }
    }

    async fn send_stt_end(&self, text: &str) {
        self.state_store.update_station(|st| {
            st.led_state = "thinking".to_string();
        });
        if let Err(err) = self.client.send_stt_end(text).await {
            debug!("send_stt_end skipped: {err}");
        }
    }

    async fn send_run_end(&self) {
        self.state_store.update_station(|st| {
            st.led_state = "idle".to_string();
        });
        self.state_store.update_media(|m| m.ducking_active = false);
        self.media_client.set_ducking(false).await;
        if let Err(err) = self.client.send_run_end().await {
            debug!("send_run_end skipped: {err}");
        }
        self.set_wake_sound_inner(true, false).await;
    }

    async fn set_wake_sound(&self, enabled: bool) {
        self.set_wake_sound_inner(enabled, false).await;
    }

    async fn sync_background_work_led(&self, active_workers: usize, voice_busy: bool) {
        PulsarBridge::sync_background_work_led(self, active_workers, voice_busy).await;
    }

    async fn announce(
        &self,
        media_url: &str,
        text: &str,
        start_conversation: bool,
        timeout: Duration,
    ) -> bool {
        let my_announce_seq = self.announce_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let start_turn_seq = self.current_fsm_turn_seq().await;

        self.state_store.update_station(|st| {
            st.announce_status = "playing".to_string();
            st.led_state = "speaking".to_string();
        });
        self.state_store.update_media(|m| m.ducking_active = true);
        self.media_client.set_ducking(true).await;

        if start_conversation {
            self.set_wake_sound_inner(false, false).await;
        }

        let ok = if !self.client.is_connected() {
            debug!("Mock/offline Pulsar announce: url={media_url} follow_up={start_conversation}");
            true
        } else {
            match self
                .client
                .announce(media_url, text, start_conversation, timeout)
                .await
            {
                Ok(success) => success,
                Err(err) => {
                    warn!("Pulsar announce failed: {err}");
                    false
                }
            }
        };

        let same_announce = self.announce_seq.load(Ordering::SeqCst) == my_announce_seq;
        let same_turn = self.current_fsm_turn_seq().await == start_turn_seq;
        if same_announce && same_turn {
            *self.last_announce_finished_at.write().unwrap() = Some(Instant::now());
            if self.state_store.finish_announce_if_idle(start_conversation) {
                self.media_client.set_ducking(false).await;
            }
        } else if same_announce {
            // A newer dialogue turn (e.g. barge-in) already owns led_state & ducking.
            *self.last_announce_finished_at.write().unwrap() = Some(Instant::now());
            self.state_store.update_station(|st| {
                st.announce_status = "idle".to_string();
            });
        }
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_entity_id_and_matches_entity() {
        assert_eq!(normalize_entity_id("  LED Speed "), "led_speed");
        assert_eq!(normalize_entity_id("Music-Visualization!!"), "music_visualization");

        // object_id takes priority over name
        let meta_with_obj = EntityMetadata::Light {
            key: 1,
            object_id: "panel".into(),
            name: "Something Else".into(),
            effects: vec![],
            supported_color_modes: vec![],
        };
        assert!(matches_entity(&meta_with_obj, "panel"));
        assert!(!matches_entity(&meta_with_obj, "something_else"));

        // fallback to normalized name when object_id is empty
        let meta_fallback = EntityMetadata::Number {
            key: 2,
            object_id: "".into(),
            name: "LED Speed".into(),
            min_value: 0.25,
            max_value: 4.0,
            step: 0.05,
        };
        assert!(matches_entity(&meta_fallback, "led_speed"));
        assert!(!matches_entity(&meta_fallback, "panel"));
    }

    #[tokio::test]
    async fn test_mute_false_preserves_active_voice_led_state() {
        let state_store = StateStore::new(false);
        let media_client = Arc::new(MediaClient::new(&crate::config::MediaConfig::default()).unwrap());
        let entity_keys = Arc::new(StdRwLock::new(EntityKeyMap {
            hardware_mic_mute: Some(10),
            microphones: Some(11),
            ..Default::default()
        }));
        let handler = PulsarHandler {
            state_store: state_store.clone(),
            media_client,
            client_ref: Arc::new(StdRwLock::new(None)),
            fsm: Arc::new(RwLock::new(None)),
            entity_keys,
            last_wake_sound_sent: Arc::new(Mutex::new(None)),
            follow_up_duration_value: Arc::new(StdRwLock::new(None)),
            follow_up_duration_bounds: Arc::new(StdRwLock::new(None)),
            follow_up_min_target: Arc::new(StdRwLock::new(12.0)),
            follow_up_sync_notify: Arc::new(tokio::sync::Notify::new()),
            last_media_player_state: StdRwLock::new(HashMap::new()),
            last_announce_finished_at: Arc::new(StdRwLock::new(None)),
            bg_led_overlay: Arc::new(Mutex::new(BgLedOverlayState::default())),
        };

        // 1. Active voice state ("speaking") must not be overwritten by hardware_mic_mute = false
        //    nor by the subsequent on_entity_state("hardware_mic_mute", false) dispatch.
        state_store.update_station(|st| {
            st.led_state = "speaking".to_string();
        });
        handler
            .on_typed_entity_state(EntityState::BinarySensorState {
                key: 10,
                state: false,
                missing_state: false,
            })
            .await;
        handler
            .on_entity_state(NamedEntityState {
                key: 10,
                name: "Hardware Mic Mute".to_string(),
                bool_state: Some(false),
            })
            .await;
        assert_eq!(
            state_store.snapshot(None, None, false)["station"]["led_state"],
            "speaking"
        );

        // 2. Fallback on_entity_state with an unmapped mute key and bool_state = false
        //    must also preserve "speaking".
        handler
            .on_entity_state(NamedEntityState {
                key: 99,
                name: "Other Mute".to_string(),
                bool_state: Some(false),
            })
            .await;
        assert_eq!(
            state_store.snapshot(None, None, false)["station"]["led_state"],
            "speaking"
        );

        // 3. Fallback on_entity_state with bool_state = false clears "red_muted" back to "idle".
        state_store.update_station(|st| {
            st.led_state = "red_muted".to_string();
        });
        handler
            .on_entity_state(NamedEntityState {
                key: 99,
                name: "Other Mute".to_string(),
                bool_state: Some(false),
            })
            .await;
        assert_eq!(
            state_store.snapshot(None, None, false)["station"]["led_state"],
            "idle"
        );
    }

    #[tokio::test]
    async fn test_media_player_state_syncs_explicit_pause_and_resume_to_browser_bridge() {
        use axum::{
            extract::State as AxumState,
            routing::{get, post},
            Json as AxumJson, Router,
        };
        use serde_json::{json, Value};
        use tokio::net::TcpListener;

        #[derive(Default)]
        struct BridgeMock {
            streaming: std::sync::atomic::AtomicBool,
            media_paused: tokio::sync::Mutex<Option<bool>>,
            controls: tokio::sync::Mutex<Vec<String>>,
        }

        let br = Arc::new(BridgeMock::default());
        br.streaming.store(true, std::sync::atomic::Ordering::SeqCst);
        *br.media_paused.lock().await = Some(false);

        let app = Router::new()
            .route(
                "/status",
                get(|AxumState(b): AxumState<Arc<BridgeMock>>| async move {
                    let streaming = b.streaming.load(std::sync::atomic::Ordering::SeqCst);
                    let media_paused = *b.media_paused.lock().await;
                    AxumJson(json!({
                        "status": "ok",
                        "streaming": streaming,
                        "has_media": true,
                        "media_paused": media_paused,
                    }))
                }),
            )
            .route(
                "/session/control",
                post(
                    |AxumState(b): AxumState<Arc<BridgeMock>>, AxumJson(body): AxumJson<Value>| async move {
                        let act = body["action"].as_str().unwrap_or("").to_string();
                        b.controls.lock().await.push(act);
                        AxumJson(json!({ "ok": true }))
                    },
                ),
            )
            .route(
                "/api",
                post(|| async { AxumJson(json!({ "result": [{ "player_id": "s1", "display_name": "S", "available": true, "state": "playing" }] })) }),
            )
            .with_state(Arc::clone(&br));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base = format!("http://{addr}");

        let media_cfg = crate::config::MediaConfig {
            music_assistant_url: base.clone(),
            music_assistant_token: crate::config::SecretString::secret("tok"),
            browser_bridge_url: base,
            ..crate::config::MediaConfig::default()
        };
        let media_client = Arc::new(MediaClient::new(&media_cfg).unwrap());
        let state_store = StateStore::new(false);
        let entity_keys = Arc::new(StdRwLock::new(EntityKeyMap {
            media_player: Some(77),
            ..Default::default()
        }));
        let last_announce_finished_at = Arc::new(StdRwLock::new(None));
        let handler = PulsarHandler {
            state_store: state_store.clone(),
            media_client: Arc::clone(&media_client),
            client_ref: Arc::new(StdRwLock::new(None)),
            fsm: Arc::new(RwLock::new(None)),
            entity_keys,
            last_wake_sound_sent: Arc::new(Mutex::new(None)),
            follow_up_duration_value: Arc::new(StdRwLock::new(None)),
            follow_up_duration_bounds: Arc::new(StdRwLock::new(None)),
            follow_up_min_target: Arc::new(StdRwLock::new(12.0)),
            follow_up_sync_notify: Arc::new(tokio::sync::Notify::new()),
            last_media_player_state: StdRwLock::new(HashMap::new()),
            last_announce_finished_at: Arc::clone(&last_announce_finished_at),
            bg_led_overlay: Arc::new(Mutex::new(BgLedOverlayState::default())),
        };

        // 1. Initial PLAYING (2) -> PAUSED (3) with !ducking_active forwards pause to bridge
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 2,
                volume: 0.5,
                muted: false,
            })
            .await;
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 3,
                volume: 0.5,
                muted: false,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(*br.controls.lock().await, vec!["pause"]);

        // 2. PAUSED (3) -> PLAYING (2) with !ducking_active forwards resume when bridge is paused
        *br.media_paused.lock().await = Some(true);
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 2,
                volume: 0.5,
                muted: false,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(*br.controls.lock().await, vec!["pause", "resume"]);

        // 3. IDLE (1) -> PAUSED (3) (when already idle) must NOT touch bridge
        br.streaming
            .store(false, std::sync::atomic::Ordering::SeqCst);
        *br.media_paused.lock().await = Some(false);
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 1,
                volume: 0.5,
                muted: false,
            })
            .await;
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 3,
                volume: 0.5,
                muted: false,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(*br.controls.lock().await, vec!["pause", "resume"]);
        br.streaming
            .store(true, std::sync::atomic::Ordering::SeqCst);

        // 4. PLAYING (2) -> PAUSED (3) while ducking_active == true must NOT touch bridge
        media_client.set_ducking(true).await;
        assert!(media_client.is_ducking_active());
        br.controls.lock().await.clear();
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 2,
                volume: 0.5,
                muted: false,
            })
            .await;
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 3,
                volume: 0.5,
                muted: false,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(br.controls.lock().await.is_empty());

        // Case A: Browser already paused without Station (paused_by_station == false, e.g. after voice pause + earcon),
        // then Station emits 3 -> 2 -> must NOT call control_browser_bridge("resume")
        media_client.set_ducking(false).await;
        media_client.set_paused_by_station(false);
        assert!(!media_client.is_paused_by_station());
        *br.media_paused.lock().await = Some(true);
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 2,
                volume: 0.5,
                muted: false,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            br.controls.lock().await.is_empty(),
            "3 -> 2 must not resume browser when paused_by_station == false"
        );

        // Case B: During station.announce_status == "playing", state_store media.ducking_active == true,
        // or within ~2s cooldown after last_announce_finished_at -> 2 -> 3 and 3 -> 2 must NOT call bridge
        *br.media_paused.lock().await = Some(false);
        state_store.update_station(|st| st.announce_status = "playing".to_string());
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 2,
                volume: 0.5,
                muted: false,
            })
            .await;
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 3,
                volume: 0.5,
                muted: false,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(br.controls.lock().await.is_empty());

        state_store.update_station(|st| st.announce_status = "idle".to_string());
        *last_announce_finished_at.write().unwrap() = Some(Instant::now());
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 2,
                volume: 0.5,
                muted: false,
            })
            .await;
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 3,
                volume: 0.5,
                muted: false,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            br.controls.lock().await.is_empty(),
            "2 -> 3 must be suppressed within announce cooldown"
        );

        // Case C: Outside announce/ducking/cooldown, genuine 2 -> 3 pauses browser (sets paused_by_station = true),
        // then 3 -> 2 resumes browser and clears paused_by_station back to false
        *last_announce_finished_at.write().unwrap() =
            Some(Instant::now() - Duration::from_secs(5));
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 2,
                volume: 0.5,
                muted: false,
            })
            .await;
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 3,
                volume: 0.5,
                muted: false,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(*br.controls.lock().await, vec!["pause"]);
        assert!(media_client.is_paused_by_station());

        *br.media_paused.lock().await = Some(true);
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 2,
                volume: 0.5,
                muted: false,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(*br.controls.lock().await, vec!["pause", "resume"]);
        assert!(!media_client.is_paused_by_station());

        // Case D: Active FSM states (LISTENING/THINKING/SPEAKING/FOLLOW_UP) suppress 2 -> 3
        // even when announce_status == "idle", ducking_active == false, and cooldown expired.
        br.controls.lock().await.clear();
        *br.media_paused.lock().await = Some(false);
        state_store.update_station(|st| {
            st.announce_status = "idle".to_string();
            st.led_state = "idle".to_string();
        });
        state_store.update_media(|m| m.ducking_active = false);
        assert!(!media_client.is_ducking_active());
        for active_fsm in ["LISTENING", "THINKING", "SPEAKING", "FOLLOW_UP"] {
            state_store.set_fsm_state(active_fsm, None);
            handler
                .on_typed_entity_state(EntityState::MediaPlayerState {
                    key: 77,
                    state: 2,
                    volume: 0.5,
                    muted: false,
                })
                .await;
            handler
                .on_typed_entity_state(EntityState::MediaPlayerState {
                    key: 77,
                    state: 3,
                    volume: 0.5,
                    muted: false,
                })
                .await;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            br.controls.lock().await.is_empty(),
            "2 -> 3 must be suppressed during active FSM dialogue states"
        );
        state_store.set_fsm_state("IDLE", None);

        srv.abort();
    }

    #[tokio::test]
    async fn test_post_announce_ducking_release_respects_fsm_idle() {
        use axum::{
            extract::State as AxumState,
            routing::{get, post},
            Json as AxumJson, Router,
        };
        use serde_json::{json, Value};
        use tokio::net::TcpListener;

        let ducks = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
        let app = Router::new()
            .route(
                "/status",
                get(|| async {
                    AxumJson(json!({
                        "status": "ok",
                        "cast_active": true,
                        "cast_audio_output": "cast"
                    }))
                }),
            )
            .route(
                "/session/duck",
                post(
                    |AxumState(d): AxumState<Arc<tokio::sync::Mutex<Vec<Value>>>>,
                     AxumJson(body): AxumJson<Value>| async move {
                        let active = body
                            .get("active")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        d.lock().await.push(body);
                        AxumJson(json!({ "ok": true, "ducked": active, "mode": "cast" }))
                    },
                ),
            )
            .with_state(Arc::clone(&ducks));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let media_cfg = crate::config::MediaConfig {
            browser_bridge_url: format!("http://{addr}"),
            ..crate::config::MediaConfig::default()
        };
        let media_client = Arc::new(MediaClient::new(&media_cfg).unwrap());
        let state_store = StateStore::new(false);
        let station_cfg = StationConfig {
            mock_mode: true,
            ..StationConfig::default()
        };
        let bridge = PulsarBridge::new(station_cfg, state_store.clone(), Arc::clone(&media_client));

        // 1. Announce with start_conversation=false while FSM is SPEAKING must NOT release ducking
        state_store.set_fsm_state("SPEAKING", None);
        assert!(
            bridge
                .announce("http://127.0.0.1/clip.wav", "Привет", false, Duration::from_secs(5))
                .await
        );
        assert!(
            media_client.is_ducking_active(),
            "post-announce must keep ducking active while FSM != IDLE"
        );
        {
            let calls = ducks.lock().await;
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0]["active"], json!(true));
        }

        // 2. Standalone one-shot announce with start_conversation=false from IDLE DOES release ducking
        state_store.set_fsm_state("IDLE", None);
        assert!(
            bridge
                .announce("http://127.0.0.1/clip2.wav", "Готово", false, Duration::from_secs(5))
                .await
        );
        assert!(
            !media_client.is_ducking_active(),
            "post-announce from IDLE must release ducking"
        );
        {
            let calls = ducks.lock().await;
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[1]["active"], json!(false));
        }

        srv.abort();
    }

    #[tokio::test]
    async fn test_sendspin_playing_to_idle_pauses_browser_and_idle_to_playing_resumes() {
        use axum::{
            extract::State as AxumState,
            routing::{get, post},
            Json as AxumJson, Router,
        };
        use serde_json::{json, Value};
        use tokio::net::TcpListener;

        #[derive(Default)]
        struct BridgeMock {
            streaming: std::sync::atomic::AtomicBool,
            last_stream_ended_age_sec: tokio::sync::Mutex<Option<f64>>,
            media_paused: tokio::sync::Mutex<Option<bool>>,
            audio_active: tokio::sync::Mutex<Option<bool>>,
            cast_active: std::sync::atomic::AtomicBool,
            cast_audio_output: tokio::sync::Mutex<String>,
            duck_delay_ms: std::sync::atomic::AtomicU64,
            controls: tokio::sync::Mutex<Vec<String>>,
        }

        let br = Arc::new(BridgeMock::default());
        br.streaming.store(false, std::sync::atomic::Ordering::SeqCst);
        *br.last_stream_ended_age_sec.lock().await = Some(0.05);
        *br.media_paused.lock().await = Some(false);
        *br.audio_active.lock().await = Some(true);

        let app = Router::new()
            .route(
                "/status",
                get(|AxumState(b): AxumState<Arc<BridgeMock>>| async move {
                    let streaming = b.streaming.load(std::sync::atomic::Ordering::SeqCst);
                    let last_age = *b.last_stream_ended_age_sec.lock().await;
                    let media_paused = *b.media_paused.lock().await;
                    let audio_active = *b.audio_active.lock().await;
                    let cast_active = b.cast_active.load(std::sync::atomic::Ordering::SeqCst);
                    let cast_audio_output = b.cast_audio_output.lock().await.clone();
                    AxumJson(json!({
                        "status": "ok",
                        "streaming": streaming,
                        "last_stream_ended_age_sec": last_age,
                        "has_media": media_paused.is_some(),
                        "media_paused": media_paused,
                        "audio_active": audio_active,
                        "cast_active": cast_active,
                        "cast_audio_output": cast_audio_output,
                    }))
                }),
            )
            .route(
                "/session/control",
                post(
                    |AxumState(b): AxumState<Arc<BridgeMock>>, AxumJson(body): AxumJson<Value>| async move {
                        let act = body["action"].as_str().unwrap_or("").to_string();
                        b.controls.lock().await.push(act);
                        AxumJson(json!({ "ok": true }))
                    },
                ),
            )
            .route(
                "/session/duck",
                post(|AxumState(b): AxumState<Arc<BridgeMock>>| async move {
                    let delay = b.duck_delay_ms.load(std::sync::atomic::Ordering::SeqCst);
                    if delay > 0 {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                    AxumJson(json!({ "ok": true, "ducked": false, "mode": "cast" }))
                }),
            )
            .with_state(Arc::clone(&br));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base = format!("http://{addr}");

        let media_cfg = crate::config::MediaConfig {
            music_assistant_url: base.clone(),
            music_assistant_token: crate::config::SecretString::secret("tok"),
            browser_bridge_url: base,
            ..crate::config::MediaConfig::default()
        };
        let media_client = Arc::new(MediaClient::new(&media_cfg).unwrap());
        let state_store = StateStore::new(false);
        let entity_keys = Arc::new(StdRwLock::new(EntityKeyMap {
            media_player: Some(77),
            ..Default::default()
        }));
        let last_announce_finished_at = Arc::new(StdRwLock::new(Some(Instant::now())));
        let handler = PulsarHandler {
            state_store: state_store.clone(),
            media_client: Arc::clone(&media_client),
            client_ref: Arc::new(StdRwLock::new(None)),
            fsm: Arc::new(RwLock::new(None)),
            entity_keys,
            last_wake_sound_sent: Arc::new(Mutex::new(None)),
            follow_up_duration_value: Arc::new(StdRwLock::new(None)),
            follow_up_duration_bounds: Arc::new(StdRwLock::new(None)),
            follow_up_min_target: Arc::new(StdRwLock::new(12.0)),
            follow_up_sync_notify: Arc::new(tokio::sync::Notify::new()),
            last_media_player_state: StdRwLock::new(HashMap::new()),
            last_announce_finished_at,
            bg_led_overlay: Arc::new(Mutex::new(BgLedOverlayState::default())),
        };

        // 1. Local "Алиса стоп" on Station -> Pulsar Sendspin PLAYING (2) -> ANNOUNCING (4) -> IDLE (1)
        //    after MA already closed /stream.flac (streaming=false, last_stream_ended_age_sec=0.05)
        //    must pause browser media even within announce cooldown and update state_store immediately.
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 2,
                volume: 0.5,
                muted: false,
            })
            .await;
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 4,
                volume: 0.5,
                muted: false,
            })
            .await;
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 1,
                volume: 0.5,
                muted: false,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(*br.controls.lock().await, vec!["pause"]);
        assert!(media_client.is_paused_by_station());
        assert_eq!(
            state_store.snapshot(None, None, false)["media"]["playback_state"],
            "paused"
        );

        // 2. Local "Алиса продолжи" -> Sendspin IDLE (1) -> PLAYING (2) with streaming=true
        //    and media_paused=true resumes browser media.
        br.streaming.store(true, std::sync::atomic::Ordering::SeqCst);
        *br.last_stream_ended_age_sec.lock().await = None;
        *br.media_paused.lock().await = Some(true);
        *br.audio_active.lock().await = Some(false);
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 2,
                volume: 0.5,
                muted: false,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(*br.controls.lock().await, vec!["pause", "resume"]);
        assert!(!media_client.is_paused_by_station());

        // 3. Native MA track ending (streaming=false, last_stream_ended_age_sec=None)
        //    must NOT pause an unrelated open browser tab.
        br.controls.lock().await.clear();
        br.streaming.store(false, std::sync::atomic::Ordering::SeqCst);
        *br.last_stream_ended_age_sec.lock().await = None;
        *br.media_paused.lock().await = Some(false);
        *br.audio_active.lock().await = Some(true);
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 1,
                volume: 0.5,
                muted: false,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            br.controls.lock().await.is_empty(),
            "native MA PLAYING -> IDLE must not pause unrelated browser tab"
        );

        // 4. Internal MA stop (e.g. Cast switch to audio_output=cast) must NOT pause browser.
        *br.last_stream_ended_age_sec.lock().await = Some(0.02);
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 2,
                volume: 0.5,
                muted: false,
            })
            .await;
        media_client.mark_internal_ma_stop();
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 1,
                volume: 0.5,
                muted: false,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            br.controls.lock().await.is_empty(),
            "internal MA stop must not trigger station-initiated browser pause"
        );

        // 5. Cast-only audio (cast_active=true, cast_audio_output="cast") must NOT pause browser.
        br.cast_active.store(true, std::sync::atomic::Ordering::SeqCst);
        *br.cast_audio_output.lock().await = "cast".to_string();
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 2,
                volume: 0.5,
                muted: false,
            })
            .await;
        handler
            .on_typed_entity_state(EntityState::MediaPlayerState {
                key: 77,
                state: 1,
                volume: 0.5,
                muted: false,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            br.controls.lock().await.is_empty(),
            "cast-only playback must not be paused on Station PLAYING -> IDLE"
        );

        // 6. Raced spawn_set_ducking(true) followed immediately by set_ducking(false)
        //    must not leave ducking active.
        br.duck_delay_ms
            .store(120, std::sync::atomic::Ordering::SeqCst);
        media_client.spawn_set_ducking(true);
        tokio::time::sleep(Duration::from_millis(20)).await;
        media_client.set_ducking(false).await;
        tokio::time::sleep(Duration::from_millis(160)).await;
        assert!(
            !media_client.is_ducking_active(),
            "stale spawn_set_ducking(true) must not re-enable ducking after set_ducking(false)"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn bg_work_led_overlay_snapshots_once_respects_voice_and_mute_and_restores() {
        let store = StateStore::new(false);
        let media = Arc::new(MediaClient::new(&crate::config::MediaConfig::default()).unwrap());
        let bridge = PulsarBridge::new(
            StationConfig {
                mock_mode: true,
                ..Default::default()
            },
            store.clone(),
            media,
        );
        store.update_station(|st| {
            st.led_panel.synced = true;
            st.led_panel.on = true;
            st.led_panel.effect = "Lava".to_string();
            st.led_panel.led_speed = 0.75;
            st.led_panel.available_effects = vec!["Lava".to_string(), "waves".to_string()];
        });

        // 0 -> 1 while voice_busy=true snapshots original state without activating overlay yet.
        bridge.sync_background_work_led(1, true).await;
        let p = store.led_panel_snapshot(None);
        assert_eq!(p.effect, "Lava");
        assert!((p.led_speed - 0.75).abs() < 1e-4);

        // Returning to idle activates Waves at 1.50 (matched case-insensitively to "waves").
        bridge.sync_background_work_led(1, false).await;
        let p = store.led_panel_snapshot(None);
        assert!(p.on);
        assert_eq!(p.effect, "waves");
        assert!((p.led_speed - 1.50).abs() < 1e-4);

        // 1 -> 2 must NOT overwrite the original snapshot.
        bridge.sync_background_work_led(2, false).await;
        assert_eq!(store.led_panel_snapshot(None).effect, "waves");

        // Voice interaction pauses overlay and restores pre-worker panel temporarily.
        bridge.sync_background_work_led(2, true).await;
        let p = store.led_panel_snapshot(None);
        assert_eq!(p.effect, "Lava");
        assert!((p.led_speed - 0.75).abs() < 1e-4);

        // Idle again re-activates overlay.
        bridge.sync_background_work_led(1, false).await;
        assert_eq!(store.led_panel_snapshot(None).effect, "waves");

        // Mute while worker finishes defers restore until unmuted.
        store.update_station(|st| {
            st.mic_muted = true;
            st.led_state = "red_muted".to_string();
        });
        bridge.sync_background_work_led(0, false).await;
        assert_eq!(store.led_panel_snapshot(None).effect, "waves");

        // Unmute restores original panel cleanly.
        store.update_station(|st| {
            st.mic_muted = false;
            st.led_state = "idle".to_string();
        });
        bridge.sync_background_work_led(0, false).await;
        let p = store.led_panel_snapshot(None);
        assert!(p.on);
        assert_eq!(p.effect, "Lava");
        assert!((p.led_speed - 0.75).abs() < 1e-4);
    }

    #[tokio::test]
    async fn bg_work_led_defers_synced_until_initial_states_and_restores_after_offline_completion()
    {
        let store = StateStore::new(false);
        let media = Arc::new(MediaClient::new(&crate::config::MediaConfig::default()).unwrap());
        let bridge = PulsarBridge::new(
            StationConfig {
                mock_mode: false,
                ..Default::default()
            },
            store.clone(),
            Arc::clone(&media),
        );

        let handler = PulsarHandler {
            state_store: store.clone(),
            media_client: Arc::clone(&media),
            client_ref: Arc::new(StdRwLock::new(None)),
            fsm: Arc::clone(&bridge.fsm_slot),
            entity_keys: Arc::clone(&bridge.entity_keys),
            last_wake_sound_sent: Arc::clone(&bridge.last_wake_sound_sent),
            follow_up_duration_value: Arc::clone(&bridge.follow_up_duration_value),
            follow_up_duration_bounds: Arc::clone(&bridge.follow_up_duration_bounds),
            follow_up_min_target: Arc::clone(&bridge.follow_up_min_target),
            follow_up_sync_notify: Arc::clone(&bridge.follow_up_sync_notify),
            last_media_player_state: StdRwLock::new(HashMap::new()),
            last_announce_finished_at: Arc::clone(&bridge.last_announce_finished_at),
            bg_led_overlay: Arc::clone(&bridge.bg_led_overlay),
        };

        let mut entity_metas = HashMap::new();
        entity_metas.insert(
            10,
            EntityMetadata::Light {
                key: 10,
                object_id: "panel".to_string(),
                name: "Panel".to_string(),
                effects: vec!["Lava".to_string(), "Waves".to_string()],
                supported_color_modes: vec![35],
            },
        );
        entity_metas.insert(
            11,
            EntityMetadata::Number {
                key: 11,
                object_id: "led_speed".to_string(),
                name: "LED Speed".to_string(),
                min_value: 0.1,
                max_value: 2.0,
                step: 0.05,
            },
        );
        let dev_info = ConnectedDeviceInfo {
            server_info: "pulsar".to_string(),
            device_name: "yandexmidi".to_string(),
            mac_address: "00:11:22:33:44:55".to_string(),
            voice_feature_flags: 0,
            entity_count: 2,
            entities: HashMap::new(),
            entity_metas,
        };

        // 1. on_connected must NOT mark led_panel.synced = true before LightState & led_speed arrive.
        handler.on_connected(dev_info.clone()).await;
        assert!(
            !store.led_panel_snapshot(None).synced,
            "on_connected must not prematurely set led_panel.synced = true"
        );

        // LightState alone is not enough while led_speed entity was discovered.
        handler
            .on_typed_entity_state(EntityState::LightState {
                key: 10,
                state: true,
                brightness: 0.8,
                color_brightness: 1.0,
                red: 1.0,
                green: 0.5,
                blue: 0.2,
                effect: "Lava".to_string(),
            })
            .await;
        assert!(
            !store.led_panel_snapshot(None).synced,
            "led_panel.synced must wait for discovered led_speed NumberState"
        );

        // Arrival of led_speed completes initial sync.
        handler
            .on_typed_entity_state(EntityState::NumberState {
                key: 11,
                state: 0.65,
                missing_state: false,
            })
            .await;
        let synced_snap = store.led_panel_snapshot(None);
        assert!(synced_snap.synced);
        assert_eq!(synced_snap.effect, "Lava");
        assert!((synced_snap.led_speed - 0.65).abs() < 1e-4);

        // 2. Snapshot pre-worker state, simulate overlay active, then offline apply_led_patch
        //    must NOT mutate saved_panel before send succeeds.
        {
            let mut ov = bridge.bg_led_overlay.lock().await;
            ov.active_workers = 1;
            ov.overlay_applied = true;
            ov.saved_panel = Some(LedPanelSnapshot {
                on: true,
                effect: "Lava".to_string(),
                led_speed: 0.65,
            });
        }
        let offline_err = bridge
            .apply_led_patch(&LedPatch {
                effect: Some("Night".to_string()),
                led_speed: Some(0.25),
                ..Default::default()
            })
            .await;
        assert!(matches!(offline_err, Err(LedControlError::Offline)));
        assert_eq!(
            bridge
                .bg_led_overlay
                .lock()
                .await
                .saved_panel
                .as_ref()
                .map(|s| s.effect.as_str()),
            Some("Lava"),
            "failed apply_led_patch must not mutate saved_panel"
        );

        // 3. Offline restore failure (Err(Offline)) while synced must retain saved_panel.
        bridge.sync_background_work_led(0, false).await;
        assert_eq!(
            bridge
                .bg_led_overlay
                .lock()
                .await
                .saved_panel
                .as_ref()
                .map(|s| s.effect.as_str()),
            Some("Lava"),
            "saved_panel must be retained when send_overlay_led_patch returns Err(Offline)"
        );

        // 4. Disconnect + worker completion while offline must also retain saved_panel.
        handler.on_disconnected(false, Some("lost".to_string())).await;
        assert!(!store.led_panel_snapshot(None).synced);
        bridge.sync_background_work_led(0, false).await;
        assert_eq!(
            bridge
                .bg_led_overlay
                .lock()
                .await
                .saved_panel
                .as_ref()
                .map(|s| s.effect.as_str()),
            Some("Lava"),
            "offline worker completion must retain saved_panel for restore on reconnect"
        );

        // 5. Reconnect with FSM wired triggers sync_background_work_led once synced,
        //    invoking the station bridge with active_workers == 0 so restore runs.
        struct SpyLedStation {
            sync_calls: Arc<tokio::sync::Mutex<Vec<(usize, bool)>>>,
        }
        #[async_trait]
        impl StationBridge for SpyLedStation {
            async fn send_run_start(&self) {}
            async fn send_stt_end(&self, _text: &str) {}
            async fn send_run_end(&self) {}
            async fn announce(&self, _: &str, _: &str, _: bool, _: Duration) -> bool {
                true
            }
            async fn sync_background_work_led(&self, active_workers: usize, voice_busy: bool) {
                self.sync_calls
                    .lock()
                    .await
                    .push((active_workers, voice_busy));
            }
        }
        let sync_calls = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let opencode = crate::opencode::client::OpenCodeClient::new(
            crate::config::OpenCodeConfig {
                mock_mode: true,
                ..Default::default()
            },
            Some(store.clone()),
            None,
        );
        let srv = crate::http_server::EngramHttpServer::new(
            crate::config::AppConfig::default(),
            store.clone(),
        );
        let fsm = DialogueFsm::new(
            crate::config::DialogueConfig::default(),
            store.clone(),
            Arc::new(crate::ml_client::MockMlClient::from_voice_config(
                &crate::config::VoiceConfig::default(),
            )),
            opencode,
            Arc::new(SpyLedStation {
                sync_calls: Arc::clone(&sync_calls),
            }),
            srv.clips(),
            None,
            None,
            None,
            true,
        )
        .await;
        *bridge.fsm_slot.write().await = Some(fsm);

        handler.on_connected(dev_info).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            sync_calls.lock().await.is_empty(),
            "reconnect must not trigger restore before initial LED states arrive"
        );

        // Station still reports Waves/1.50 after reconnect -> once both arrive, restore triggers.
        handler
            .on_typed_entity_state(EntityState::LightState {
                key: 10,
                state: true,
                brightness: 0.8,
                color_brightness: 1.0,
                red: 1.0,
                green: 0.5,
                blue: 0.2,
                effect: "Waves".to_string(),
            })
            .await;
        handler
            .on_typed_entity_state(EntityState::NumberState {
                key: 11,
                state: 1.50,
                missing_state: false,
            })
            .await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        loop {
            if !sync_calls.lock().await.is_empty() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "reconnect sync with active_workers == 0 and saved_panel.is_some() must trigger restore"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(*sync_calls.lock().await, vec![(0, false)]);
    }
}
