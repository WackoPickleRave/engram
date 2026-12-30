use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::io::SeekFrom;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::ws::{
    Message as AxumWsMessage, WebSocket as AxumWebSocket, WebSocketUpgrade,
};
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post};
use axum::{Json, Router};
use base64::Engine as _;
use bytes::Bytes;
use futures_util::{stream, SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as TungsteniteMessage;
use tokio_util::io::ReaderStream;
use tracing::{info, warn};
use uuid::Uuid;

use crate::calendar_ics::render_ics_calendar;
use crate::cast::{
    generate_session_token, is_valid_cast_hls_filename, validate_rfc1918_cidr24,
    validate_rfc1918_ipv4, BindCastDeviceInput, CastAudioOutput, CastLatencyPreset, CastResolution,
    CastStore,
    CastTransport, UnifiedStreamSettings,
};
use crate::config::{
    load_dialogue_settings, load_opencode_settings, render_opencode_config_json,
    save_dialogue_settings, save_media_playback_settings, save_opencode_settings,
    save_voice_settings, AppConfig, BrowserMusicService, DialogueRuntimeSettings,
    MediaPlaybackMode, MediaPlaybackSettings, OpenCodeRuntimeSettings, VoiceLocalSettings,
    VoicePipelineMode, VoiceSettings,
};
use crate::db::{
    CalendarDbError, ConversationDb, NewCalendarEvent, ThreadRow, UpdateCalendarEvent,
};
use crate::dialogue::fsm::{AudioClipPublisher, DialogueFsm, FsmState, WebVoiceOutEvent};
use crate::dialogue::notifications::GentleNotificationQueue;
use crate::dialogue::thread_lifecycle::VoiceThreadLifecycleState;
use crate::memory_consolidator::MAX_CONSOLIDATION_ATTEMPTS;
use crate::led_engine_client::{
    validate_effect_id, LedCatalogResponse, LedEngineClient, LedEngineError,
    MAX_EFFECT_SOURCE_BYTES,
};
use crate::led_frame_hub::{LedFrameHub, LedFrameSubscription, LED_FRAME_BYTES};
use crate::log_buffer::{
    demo_log_entries, filter_log_entries, LogBuffer, LogQueryFilter, LogSeverity,
    AVAILABLE_LOG_SOURCES, DEFAULT_LOG_BUFFER_CAPACITY,
};
use crate::media_client::MediaClient;
use crate::memory::{demo_memory_graph, demo_memory_note, read_vault_note, NoteReadError};
use crate::messengers::{
    default_messengers_file, MessengerError, MessengerInput, MessengersStore,
};
use crate::opencode::client::OpenCodeClient;
use crate::opencode::task_manager::BackgroundTaskManager;
use crate::t3_watch::T3WatchManager;
use crate::pulsar_bridge::{LedControlError, LedController, LedPatch, PulsarBridge};
use crate::room_correction::{
    RoomCorrectionError, RoomCorrectionService, SetLoudnessLevelingRequest,
    ToggleRoomCorrectionRequest,
};
use crate::skills::{
    parse_opencode_skills_list_response, sync_to_opencode_home, CreateSkillRequest,
    OpenCodeReloadResponse, OpenCodeReloadStatus, SkillsError, SkillsManager,
    WriteSkillFileRequest,
};
use crate::state::{
    ActiveTurnSnapshot, ActivityEvent, ApprovalRecord, BackgroundTaskRecord, LedPanelState,
    StateStore, T3WatchRecord, UserInputRequestRecord,
};
use crate::wav::{make_streaming_wav_header, pcm16_to_wav};

include!(concat!(env!("OUT_DIR"), "/embedded_web.rs"));

enum ClipPayload {
    Static(Bytes),
    Stream {
        tx: Option<mpsc::UnboundedSender<Option<Bytes>>>,
        rx: Option<mpsc::UnboundedReceiver<Option<Bytes>>>,
        aborted: Arc<AtomicBool>,
        abort_notify: Arc<Notify>,
    },
}

struct AudioClip {
    sample_rate: u32,
    created_at: Instant,
    last_activity_at: Instant,
    aborted: bool,
    finished: bool,
    payload: ClipPayload,
}

enum ServedClip {
    Static(Bytes),
    Stream {
        sample_rate: u32,
        rx: mpsc::UnboundedReceiver<Option<Bytes>>,
        aborted: Arc<AtomicBool>,
        abort_notify: Arc<Notify>,
    },
}

pub struct TtsClipRegistry {
    url_builder: Arc<dyn Fn(&str) -> String + Send + Sync>,
    ttl: Duration,
    clips: Mutex<HashMap<String, AudioClip>>,
    web_clips: Mutex<HashMap<String, (Instant, Bytes)>>,
}

impl TtsClipRegistry {
    pub fn new(url_builder: Arc<dyn Fn(&str) -> String + Send + Sync>, ttl_sec: f64) -> Self {
        Self {
            url_builder,
            ttl: Duration::from_secs_f64(ttl_sec.max(0.01)),
            clips: Mutex::new(HashMap::new()),
            web_clips: Mutex::new(HashMap::new()),
        }
    }

    pub fn register_web_wav(&self, wav_bytes: Vec<u8>) -> String {
        const WEB_CLIP_TTL: Duration = Duration::from_secs(600);
        const MAX_WEB_CLIPS: usize = 32;
        let now = Instant::now();
        let mut map = self.web_clips.lock().unwrap();
        map.retain(|_, (created, _)| now.saturating_duration_since(*created) <= WEB_CLIP_TTL);
        while map.len() >= MAX_WEB_CLIPS {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, (created, _))| *created)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            } else {
                break;
            }
        }
        let clip_id = Uuid::new_v4().simple().to_string()[..16].to_string();
        map.insert(clip_id.clone(), (now, Bytes::from(wav_bytes)));
        clip_id
    }

    pub fn get_web_wav(&self, clip_id: &str) -> Option<Bytes> {
        const WEB_CLIP_TTL: Duration = Duration::from_secs(600);
        let now = Instant::now();
        let mut map = self.web_clips.lock().unwrap();
        map.retain(|_, (created, _)| now.saturating_duration_since(*created) <= WEB_CLIP_TTL);
        map.get(clip_id).map(|(_, bytes)| bytes.clone())
    }

    pub fn prune_expired(&self) -> usize {
        let now = Instant::now();
        let mut map = self.clips.lock().unwrap();
        let expired: Vec<String> = map
            .iter()
            .filter(|(_, c)| match &c.payload {
                ClipPayload::Static(_) => now.saturating_duration_since(c.created_at) > self.ttl,
                ClipPayload::Stream { rx, .. } => {
                    if rx.is_some() {
                        // Unclaimed stream: expire by created_at + ttl.
                        now.saturating_duration_since(c.created_at) > self.ttl
                    } else {
                        // Claimed stream (active unfinished or finished/aborted): never kill
                        // active stream by created_at + ttl; only expire after ttl of inactivity.
                        now.saturating_duration_since(c.last_activity_at) > self.ttl
                    }
                }
            })
            .map(|(k, _)| k.clone())
            .collect();
        for cid in &expired {
            if let Some(mut clip) = map.remove(cid) {
                clip.aborted = true;
                clip.finished = true;
                if let ClipPayload::Stream {
                    tx,
                    aborted,
                    abort_notify,
                    ..
                } = &mut clip.payload
                {
                    aborted.store(true, Ordering::SeqCst);
                    abort_notify.notify_waiters();
                    if let Some(sender) = tx.take() {
                        let _ = sender.send(None);
                    }
                }
            }
        }
        expired.len()
    }

    fn take_for_serving(&self, clip_id: &str) -> Option<ServedClip> {
        self.prune_expired();
        let mut map = self.clips.lock().unwrap();
        let clip = map.get_mut(clip_id)?;
        if clip.aborted {
            map.remove(clip_id);
            return None;
        }
        clip.last_activity_at = Instant::now();
        let sample_rate = clip.sample_rate;
        match &mut clip.payload {
            ClipPayload::Static(data) => {
                let bytes = data.clone();
                map.remove(clip_id);
                Some(ServedClip::Static(bytes))
            }
            ClipPayload::Stream {
                rx,
                aborted,
                abort_notify,
                ..
            } => {
                let receiver = rx.take()?;
                let ab = Arc::clone(aborted);
                let notify = Arc::clone(abort_notify);
                // Keep sender in registry so producer can keep pushing/aborting until stream finishes.
                // However rx is now None, so any repeat GET returns 404!
                Some(ServedClip::Stream {
                    sample_rate,
                    rx: receiver,
                    aborted: ab,
                    abort_notify: notify,
                })
            }
        }
    }

    pub fn delete(&self, clip_id: &str) {
        self.clips.lock().unwrap().remove(clip_id);
    }
}

#[async_trait]
impl AudioClipPublisher for TtsClipRegistry {
    fn create_stream_clip(&self, sample_rate: u32) -> (String, String) {
        self.prune_expired();
        let clip_id = Uuid::new_v4().simple().to_string()[..16].to_string();
        let (tx, rx) = mpsc::unbounded_channel();
        let now = Instant::now();
        let clip = AudioClip {
            sample_rate,
            created_at: now,
            last_activity_at: now,
            aborted: false,
            finished: false,
            payload: ClipPayload::Stream {
                tx: Some(tx),
                rx: Some(rx),
                aborted: Arc::new(AtomicBool::new(false)),
                abort_notify: Arc::new(Notify::new()),
            },
        };
        self.clips.lock().unwrap().insert(clip_id.clone(), clip);
        let url = (self.url_builder)(&clip_id);
        (clip_id, url)
    }

    async fn push_pcm_chunk(&self, clip_id: &str, pcm16: Vec<u8>) {
        let sender = {
            let mut map = self.clips.lock().unwrap();
            let Some(clip) = map.get_mut(clip_id) else {
                return;
            };
            if clip.aborted || clip.finished {
                return;
            }
            clip.last_activity_at = Instant::now();
            match &clip.payload {
                ClipPayload::Stream { tx, .. } => tx.clone(),
                ClipPayload::Static(_) => None,
            }
        };
        if let Some(tx) = sender {
            let _ = tx.send(Some(Bytes::from(pcm16)));
        }
    }

    async fn finish_clip(&self, clip_id: &str) {
        let mut map = self.clips.lock().unwrap();
        let Some(clip) = map.get_mut(clip_id) else {
            return;
        };
        if clip.finished {
            return;
        }
        clip.finished = true;
        clip.last_activity_at = Instant::now();
        if let ClipPayload::Stream { tx, .. } = &mut clip.payload {
            if let Some(sender) = tx.take() {
                let _ = sender.send(None);
            }
        }
    }

    async fn abort_clip(&self, clip_id: &str) {
        let mut map = self.clips.lock().unwrap();
        let Some(clip) = map.get_mut(clip_id) else {
            return;
        };
        clip.aborted = true;
        clip.finished = true;
        clip.last_activity_at = Instant::now();
        if let ClipPayload::Stream {
            tx,
            aborted,
            abort_notify,
            ..
        } = &mut clip.payload
        {
            aborted.store(true, Ordering::SeqCst);
            abort_notify.notify_waiters();
            if let Some(sender) = tx.take() {
                let _ = sender.send(None);
            }
        }
    }

    fn create_static_wav_clip(&self, pcm16: &[u8], sample_rate: u32) -> (String, String) {
        self.prune_expired();
        let clip_id = Uuid::new_v4().simple().to_string()[..16].to_string();
        let wav_bytes = Bytes::from(pcm16_to_wav(pcm16, sample_rate));
        let now = Instant::now();
        let clip = AudioClip {
            sample_rate,
            created_at: now,
            last_activity_at: now,
            aborted: false,
            finished: true,
            payload: ClipPayload::Static(wav_bytes),
        };
        self.clips.lock().unwrap().insert(clip_id.clone(), clip);
        let url = (self.url_builder)(&clip_id);
        (clip_id, url)
    }
}

#[derive(Clone)]
struct ServerAppState {
    config: Arc<AppConfig>,
    state_store: StateStore,
    conversation_db: Arc<tokio::sync::RwLock<Option<Arc<ConversationDb>>>>,
    log_buffer: LogBuffer,
    clips: Arc<TtsClipRegistry>,
    task_manager: Arc<tokio::sync::RwLock<Option<Arc<BackgroundTaskManager>>>>,
    opencode_client: Arc<tokio::sync::RwLock<Option<Arc<OpenCodeClient>>>>,
    led_controller: Arc<tokio::sync::RwLock<Option<Arc<dyn LedController>>>>,
    pulsar_bridge: Arc<tokio::sync::RwLock<Option<Arc<PulsarBridge>>>>,
    dialogue_fsm: Arc<tokio::sync::RwLock<Option<Arc<DialogueFsm>>>>,
    notification_queue: Arc<tokio::sync::RwLock<Option<Arc<GentleNotificationQueue>>>>,
    media_client: Arc<tokio::sync::RwLock<Option<Arc<MediaClient>>>>,
    t3_watch: Arc<tokio::sync::RwLock<Option<Arc<T3WatchManager>>>>,
    phone_notifier: Arc<tokio::sync::RwLock<Option<Arc<dyn crate::notify::PhoneNotifier>>>>,
    cast_store: Arc<CastStore>,
    messengers_store: Arc<MessengersStore>,
    room_correction: Arc<RoomCorrectionService>,
    led_frame_hub: Arc<LedFrameHub>,
    led_engine: LedEngineClient,
    skills_manager: Arc<SkillsManager>,
    memory_store: Arc<crate::qdrant_memory::QdrantMemoryStore>,
    memory_consolidator: Arc<tokio::sync::RwLock<Option<Arc<crate::memory_consolidator::MemoryConsolidator>>>>,
    yaml_config_path: Arc<tokio::sync::RwLock<Option<PathBuf>>>,
    yaml_write_lock: Arc<tokio::sync::Mutex<()>>,
    local_voice_settings: Arc<tokio::sync::RwLock<VoiceLocalSettings>>,
    opencode_settings: Arc<tokio::sync::RwLock<OpenCodeRuntimeSettings>>,
    realtime_output_gain: Arc<tokio::sync::RwLock<f32>>,
    render_env_map: Arc<tokio::sync::RwLock<HashMap<String, String>>>,
    http_client: reqwest::Client,
    stream_http_client: reqwest::Client,
    bark_proxy_client: reqwest::Client,
}

pub struct EngramHttpServer {
    app_state: ServerAppState,
    tts_bound_port: Mutex<u16>,
    admin_bound_port: Mutex<u16>,
    shutdown_tts: tokio::sync::Mutex<Option<oneshot::Sender<()>>>,
    shutdown_admin: tokio::sync::Mutex<Option<oneshot::Sender<()>>>,
    tts_task: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    admin_task: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    reaper_task: tokio::sync::Mutex<Option<JoinHandle<()>>>,
}

impl EngramHttpServer {
    pub fn new(config: AppConfig, state_store: StateStore) -> Self {
        Self::with_log_buffer(
            config,
            state_store,
            LogBuffer::new(DEFAULT_LOG_BUFFER_CAPACITY),
        )
    }

    pub fn with_log_buffer(config: AppConfig, state_store: StateStore, log_buffer: LogBuffer) -> Self {
        let cfg_arc = Arc::new(config);
        let cfg_for_url = Arc::clone(&cfg_arc);
        let clips = Arc::new(TtsClipRegistry::new(
            Arc::new(move |cid| cfg_for_url.server.announce_url_for(cid)),
            cfg_arc.server.tts_clip_ttl_sec,
        ));
        let tts_port = cfg_arc.server.port;
        let admin_port = cfg_arc.server.admin_port;
        let cast_store = Arc::new(CastStore::load_or_default(
            cfg_arc.media.browser_cast_file.clone(),
        ));
        let messengers_store = Arc::new(MessengersStore::load_or_default(
            default_messengers_file(&cfg_arc.media.browser_cast_file),
        ));
        let room_correction = Arc::new(RoomCorrectionService::from_config(
            &cfg_arc.station.room_correction_url,
            cfg_arc.station.room_correction_timeout_secs,
        ));
        let led_frame_hub = Arc::new(LedFrameHub::new(
            &cfg_arc.station.room_correction_url,
            cfg_arc.station.mock_mode,
        ));
        let led_engine = if cfg_arc.station.mock_mode {
            LedEngineClient::new("")
        } else {
            LedEngineClient::new(&cfg_arc.station.room_correction_url)
        };
        let skills_manager = Arc::new(SkillsManager::new(cfg_arc.opencode.skills_dir.clone()));
        state_store.set_opencode_metadata(
            &cfg_arc.opencode.provider,
            &cfg_arc.opencode.working_model,
            &cfg_arc.voice.realtime_model,
            &cfg_arc.opencode.interactive_effort,
            &cfg_arc.opencode.tool_choice,
        );
        state_store.set_opencode_credentials_status(
            !cfg_arc.opencode.api_key.is_empty(),
            cfg_arc.voice.is_realtime_configured(),
            &cfg_arc.opencode.workspace_id,
        );
        let memory_store = crate::qdrant_memory::QdrantMemoryStore::new(
            cfg_arc.memory.clone(),
            Some(state_store.clone()),
        );
        let default_phone_notifier = crate::notify::BarkNotifier::new(cfg_arc.bark.clone())
            .ok()
            .map(|n| Arc::new(n) as Arc<dyn crate::notify::PhoneNotifier>);
        let initial_local_voice = VoiceLocalSettings::from_voice_config(&cfg_arc.voice);
        let initial_opencode_settings = load_opencode_settings(
            &cfg_arc.opencode.settings_file,
            OpenCodeRuntimeSettings::from_opencode_config(&cfg_arc.opencode),
        );
        let initial_output_gain = cfg_arc.voice.realtime_output_gain;
        state_store.update_voice(|v| {
            v.realtime_output_gain = initial_output_gain;
        });
        Self {
            app_state: ServerAppState {
                config: cfg_arc,
                state_store,
                conversation_db: Arc::new(tokio::sync::RwLock::new(None)),
                log_buffer,
                clips,
                task_manager: Arc::new(tokio::sync::RwLock::new(None)),
                opencode_client: Arc::new(tokio::sync::RwLock::new(None)),
                led_controller: Arc::new(tokio::sync::RwLock::new(None)),
                pulsar_bridge: Arc::new(tokio::sync::RwLock::new(None)),
                dialogue_fsm: Arc::new(tokio::sync::RwLock::new(None)),
                notification_queue: Arc::new(tokio::sync::RwLock::new(None)),
                media_client: Arc::new(tokio::sync::RwLock::new(None)),
                t3_watch: Arc::new(tokio::sync::RwLock::new(None)),
                phone_notifier: Arc::new(tokio::sync::RwLock::new(default_phone_notifier)),
                cast_store,
                messengers_store,
                room_correction,
                led_frame_hub,
                led_engine,
                skills_manager,
                memory_store,
                memory_consolidator: Arc::new(tokio::sync::RwLock::new(None)),
                yaml_config_path: Arc::new(tokio::sync::RwLock::new(None)),
                yaml_write_lock: Arc::new(tokio::sync::Mutex::new(())),
                local_voice_settings: Arc::new(tokio::sync::RwLock::new(initial_local_voice)),
                opencode_settings: Arc::new(tokio::sync::RwLock::new(initial_opencode_settings)),
                realtime_output_gain: Arc::new(tokio::sync::RwLock::new(initial_output_gain)),
                render_env_map: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
                http_client: reqwest::Client::builder()
                    .timeout(Duration::from_secs(25))
                    .build()
                    .unwrap_or_else(|_| reqwest::Client::new()),
                stream_http_client: reqwest::Client::builder()
                    .connect_timeout(Duration::from_secs(5))
                    .read_timeout(Duration::from_secs(30))
                    .build()
                    .unwrap_or_else(|_| reqwest::Client::new()),
                bark_proxy_client: reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(Duration::from_secs(5))
                    .timeout(Duration::from_secs(15))
                    .build()
                    .unwrap_or_else(|_| reqwest::Client::new()),
            },
            tts_bound_port: Mutex::new(tts_port),
            admin_bound_port: Mutex::new(admin_port),
            shutdown_tts: tokio::sync::Mutex::new(None),
            shutdown_admin: tokio::sync::Mutex::new(None),
            tts_task: tokio::sync::Mutex::new(None),
            admin_task: tokio::sync::Mutex::new(None),
            reaper_task: tokio::sync::Mutex::new(None),
        }
    }

    pub fn clips(&self) -> Arc<TtsClipRegistry> {
        Arc::clone(&self.app_state.clips)
    }

    pub async fn set_task_manager(&self, mgr: Arc<BackgroundTaskManager>) {
        *self.app_state.task_manager.write().await = Some(mgr);
    }

    pub async fn set_opencode_client(&self, opencode: Arc<OpenCodeClient>) {
        *self.app_state.opencode_client.write().await = Some(opencode);
    }

    pub async fn set_led_controller(&self, ctrl: Arc<dyn LedController>) {
        *self.app_state.led_controller.write().await = Some(ctrl);
    }

    pub async fn set_pulsar_bridge(&self, bridge: Arc<PulsarBridge>) {
        *self.app_state.pulsar_bridge.write().await = Some(bridge);
    }

    pub async fn set_dialogue_fsm(&self, fsm: Arc<DialogueFsm>) {
        *self.app_state.dialogue_fsm.write().await = Some(fsm);
    }

    pub async fn set_conversation_db(&self, db: Arc<ConversationDb>) {
        *self.app_state.conversation_db.write().await = Some(db);
    }

    pub async fn set_notification_queue(&self, queue: Arc<GentleNotificationQueue>) {
        *self.app_state.notification_queue.write().await = Some(queue);
    }

    pub async fn set_t3_watch(&self, mgr: Arc<T3WatchManager>) {
        *self.app_state.t3_watch.write().await = Some(mgr);
    }

    pub async fn set_phone_notifier(&self, notifier: Arc<dyn crate::notify::PhoneNotifier>) {
        *self.app_state.phone_notifier.write().await = Some(notifier);
    }

    pub async fn set_media_client(&self, mc: Arc<MediaClient>) {
        mc.set_room_correction(Arc::clone(&self.app_state.room_correction));
        self.app_state.room_correction.refresh_cache_in_background();
        *self.app_state.media_client.write().await = Some(mc);
    }

    pub fn memory_store(&self) -> Arc<crate::qdrant_memory::QdrantMemoryStore> {
        Arc::clone(&self.app_state.memory_store)
    }

    pub async fn set_memory_consolidator(
        &self,
        consolidator: Arc<crate::memory_consolidator::MemoryConsolidator>,
    ) {
        *self.app_state.memory_consolidator.write().await = Some(consolidator);
    }

    pub async fn set_yaml_config_path(&self, path: Option<PathBuf>) {
        *self.app_state.yaml_config_path.write().await = path;
    }

    pub async fn set_render_env_map(&self, env_map: HashMap<String, String>) {
        *self.app_state.render_env_map.write().await = env_map;
    }

    #[cfg(test)]
    pub(crate) fn set_room_correction_for_test(&mut self, svc: Arc<RoomCorrectionService>) {
        self.app_state.room_correction = svc;
    }

    pub fn tts_bound_port(&self) -> u16 {
        *self.tts_bound_port.lock().unwrap()
    }

    pub fn admin_bound_port(&self) -> u16 {
        *self.admin_bound_port.lock().unwrap()
    }

    fn build_tts_router(&self) -> Router {
        Router::new()
            .route("/healthz", get(handle_healthz))
            .route("/tts/{clip_file}", get(handle_tts_wav))
            .route("/media/cache/{file_name}", get(handle_media_cache))
            .route(
                "/cast/{session_token}/stream.mp4",
                get(handle_cast_public_mp4).options(handle_cast_public_mp4),
            )
            .route(
                "/cast/{session_token}/hls/{file_name}",
                get(handle_cast_public_hls).options(handle_cast_public_hls),
            )
            .fallback(handle_tts_not_found)
            .with_state(self.app_state.clone())
    }

    fn build_admin_router(&self) -> Router {
        let protected = Router::new()
            .route(
                "/api/approvals/{approval_id}/approve",
                post(handle_approve),
            )
            .route("/api/approvals/{approval_id}/deny", post(handle_deny))
            .route("/api/station/led", post(handle_station_led))
            .route("/api/station/led/catalog", get(handle_station_led_catalog))
            .route(
                "/api/station/led/effects/{id}",
                axum::routing::put(handle_station_led_effect_put)
                    .delete(handle_station_led_effect_delete)
                    .layer(axum::extract::DefaultBodyLimit::max(65536)),
            )
            .route(
                "/api/station/led/effects/{id}/vars",
                axum::routing::put(handle_station_led_effect_vars_put)
                    .delete(handle_station_led_effect_vars_delete),
            )
            .route("/api/voice/mode", post(handle_voice_mode))
            .route(
                "/api/voice/output-gain",
                get(handle_voice_output_gain_get).post(handle_voice_output_gain_post),
            )
            .route(
                "/api/voice/local-settings",
                get(handle_voice_local_settings_get).post(handle_voice_local_settings_post),
            )
            .route(
                "/api/dialogue/settings",
                get(handle_dialogue_settings_get).post(handle_dialogue_settings_post),
            )
            .route("/api/dialogue/send", post(handle_dialogue_send))
            .route("/api/dialogue/interrupt", post(handle_dialogue_interrupt))
            .route("/api/dialogue/reset", post(handle_dialogue_reset))
            .route("/api/threads", get(handle_threads_list))
            .route("/api/threads/search", get(handle_threads_search))
            .route("/api/threads/{id}/messages", get(handle_thread_messages))
            .route(
                "/api/dialogue/voice",
                post(handle_dialogue_voice)
                    .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024)),
            )
            .route("/api/dialogue/tts", post(handle_dialogue_tts))
            .route(
                "/api/dialogue/voice-clip/{clip_file}",
                get(handle_dialogue_voice_clip),
            )
            .route(
                "/api/dialogue/input/{request_id}/respond",
                post(handle_dialogue_input_respond),
            )
            .route("/api/media/control", post(handle_media_control))
            .route(
                "/api/media/music-assistant/refresh",
                post(handle_ma_refresh),
            )
            .route(
                "/api/media/music-assistant/connect",
                post(handle_ma_connect),
            )
            .route("/api/opencode/status", get(handle_opencode_status))
            .route(
                "/api/opencode/settings",
                get(handle_opencode_settings_get).post(handle_opencode_settings_post),
            )
            .route(
                "/api/opencode/credentials",
                post(handle_opencode_credentials),
            )
            .route("/api/tasks/spawn", post(handle_task_spawn))
            .route("/api/tasks", get(handle_task_list))
            .route("/api/tasks/{task_id}", get(handle_task_status))
            .route("/api/tasks/{task_id}/steer", post(handle_task_steer))
            .route("/api/tasks/{task_id}/cancel", post(handle_task_cancel))
            .route("/api/notify/status", get(handle_notify_status))
            .route("/api/notify/settings", post(handle_notify_settings))
            .route("/api/notify/send", post(handle_notify_send))
            .route(
                "/api/calendar/events",
                get(handle_calendar_list).post(handle_calendar_create),
            )
            .route(
                "/api/calendar/events/{id}",
                get(handle_calendar_get)
                    .patch(handle_calendar_update)
                    .put(handle_calendar_update)
                    .delete(handle_calendar_delete),
            )
            .route("/api/calendar/events/{id}/run", post(handle_calendar_run))
            .route(
                "/api/calendar/subscription",
                get(handle_calendar_subscription_get),
            )
            .route(
                "/api/calendar/subscription/rotate",
                post(handle_calendar_subscription_rotate),
            )
            .route("/api/calendar/export.ics", get(handle_calendar_export_ics))
            .route("/api/browser/status", get(handle_browser_status))
            .route("/api/browser/select", post(handle_browser_select))
            .route("/api/browser/restart", post(handle_browser_restart))
            .route(
                "/api/browser/clipboard",
                get(handle_browser_clipboard_get).post(handle_browser_clipboard_post),
            )
            .route("/api/browser/vnc/{*path}", get(handle_browser_vnc_asset))
            .route(
                "/api/browser/credentials",
                get(handle_browser_credentials_list).post(handle_browser_credentials_create),
            )
            .route(
                "/api/browser/credentials/match",
                get(handle_browser_credentials_match),
            )
            .route(
                "/api/browser/credentials/{id}",
                axum::routing::put(handle_browser_credentials_update)
                    .delete(handle_browser_credentials_delete),
            )
            .route(
                "/api/messengers",
                get(handle_messengers_list).post(handle_messengers_create),
            )
            .route(
                "/api/messengers/{id}",
                axum::routing::put(handle_messengers_update).delete(handle_messengers_delete),
            )
            .route("/api/cast/state", get(handle_cast_state))
            .route("/api/cast/settings", post(handle_cast_settings))
            .route("/api/cast/discover", post(handle_cast_discover))
            .route("/api/cast/devices", post(handle_cast_bind_device))
            .route("/api/cast/devices/{id}", delete(handle_cast_delete_device))
            .route("/api/cast/start", post(handle_cast_start))
            .route("/api/cast/stop", post(handle_cast_stop))
            .route("/api/memory/graph", get(handle_memory_graph))
            .route("/api/memory/note", get(handle_memory_note))
            .route("/api/memory/search", post(handle_memory_search))
            .route("/api/memory/upsert", post(handle_memory_upsert))
            .route("/api/memory/link", post(handle_memory_link))
            .route("/api/memory/consolidate", post(handle_memory_consolidate))
            .route("/api/skills", get(handle_skills_list))
            .route(
                "/api/skills/file",
                get(handle_skills_get_file)
                    .put(handle_skills_put_file)
                    .delete(handle_skills_delete_file),
            )
            .route("/api/skills/create", post(handle_skills_create))
            .route(
                "/api/opencode/reload-status",
                get(handle_opencode_reload_status),
            )
            .route("/api/opencode/reload", post(handle_opencode_reload))
            .route(
                "/api/media/playback-mode",
                get(handle_get_media_playback_mode).post(handle_set_media_playback_mode),
            )
            .route("/api/logs", get(handle_logs))
            .route("/api/logs/stream", get(handle_logs_stream))
            .route(
                "/api/audio/room-correction",
                get(handle_room_correction_status),
            )
            .route(
                "/api/audio/room-correction/toggle",
                post(handle_room_correction_toggle),
            )
            .route(
                "/api/audio/room-correction/calibrate",
                post(handle_room_correction_calibrate),
            )
            .route(
                "/api/audio/leveling",
                post(handle_loudness_leveling),
            )
            .route(
                "/internal/media/playback-mode",
                get(handle_get_media_playback_mode),
            )
            .route(
                "/internal/media/ducking/clear",
                post(handle_clear_media_ducking),
            )
            .route("/internal/tasks/spawn", post(handle_task_spawn))
            .route("/internal/tasks", get(handle_task_list))
            .route("/internal/tasks/{task_id}", get(handle_task_status))
            .route("/internal/tasks/{task_id}/steer", post(handle_task_steer))
            .route("/internal/tasks/{task_id}/cancel", post(handle_task_cancel))
            .route("/internal/t3/watch", post(handle_t3_watch_register))
            .route("/internal/t3/watches", get(handle_t3_watch_list))
            .route("/internal/memory/search", post(handle_memory_search))
            .route("/internal/memory/upsert", post(handle_memory_upsert))
            .route("/internal/memory/link", post(handle_memory_link))
            .layer(middleware::from_fn_with_state(
                self.app_state.clone(),
                admin_auth_middleware,
            ));

        Router::new()
            .route("/", get(handle_dashboard))
            .route("/assets/{file}", get(handle_asset))
            .route("/assets/novnc/{*path}", get(handle_browser_vnc_asset))
            .route("/healthz", get(handle_healthz))
            .route("/readyz", get(handle_readyz))
            .route("/api/status", get(handle_status))
            .route("/api/led/stream", get(handle_led_stream))
            .route("/api/activity/stream", get(handle_activity_stream))
            .route("/api/browser/vnc/ws", get(handle_browser_vnc_ws))
            .route("/api/dialogue/voice/ws", get(handle_dialogue_voice_ws))
            .route("/api/calendar/feed.ics", get(handle_calendar_feed_ics))
            .route("/bark", any(handle_bark_proxy))
            .route("/bark/", any(handle_bark_proxy))
            .route("/bark/{*path}", any(handle_bark_proxy))
            .merge(protected)
            .layer(middleware::from_fn_with_state(
                self.app_state.clone(),
                bark_host_routing_middleware,
            ))
            .with_state(self.app_state.clone())
    }

    pub async fn start(&self) -> anyhow::Result<()> {
        let tts_addr: SocketAddr = format!(
            "{}:{}",
            self.app_state.config.server.host, self.app_state.config.server.port
        )
        .parse()?;
        let admin_addr: SocketAddr = format!(
            "{}:{}",
            self.app_state.config.server.admin_host, self.app_state.config.server.admin_port
        )
        .parse()?;

        let tts_listener = TcpListener::bind(tts_addr).await?;
        let tts_actual = tts_listener.local_addr()?;
        *self.tts_bound_port.lock().unwrap() = tts_actual.port();

        let admin_listener = TcpListener::bind(admin_addr).await?;
        let admin_actual = admin_listener.local_addr()?;
        *self.admin_bound_port.lock().unwrap() = admin_actual.port();

        let tts_router = self.build_tts_router();
        let admin_router = self.build_admin_router();

        let (tts_tx, tts_rx) = oneshot::channel::<()>();
        let (admin_tx, admin_rx) = oneshot::channel::<()>();

        *self.shutdown_tts.lock().await = Some(tts_tx);
        *self.shutdown_admin.lock().await = Some(admin_tx);

        *self.tts_task.lock().await = Some(tokio::spawn(async move {
            let _ = axum::serve(tts_listener, tts_router)
                .with_graceful_shutdown(async {
                    let _ = tts_rx.await;
                })
                .await;
        }));

        *self.admin_task.lock().await = Some(tokio::spawn(async move {
            let _ = axum::serve(admin_listener, admin_router)
                .with_graceful_shutdown(async {
                    let _ = admin_rx.await;
                })
                .await;
        }));

        let clips = Arc::clone(&self.app_state.clips);
        *self.reaper_task.lock().await = Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(10));
            loop {
                interval.tick().await;
                clips.prune_expired();
            }
        }));

        // Best-effort cleanup of any orphaned Cast session on browser-audio-bridge
        let bridge_url = bridge_base_url(&self.app_state);
        if !bridge_url.is_empty() {
            let cast_store = Arc::clone(&self.app_state.cast_store);
            let http_client = self.app_state.http_client.clone();
            let admin_token = self
                .app_state
                .config
                .server
                .admin_token
                .expose()
                .trim()
                .to_string();
            tokio::spawn(async move {
                if cast_store.is_starting() || cast_store.runtime_snapshot().active {
                    return;
                }
                let stop_url = format!("{bridge_url}/cast/stop");
                let mut req = http_client
                    .post(&stop_url)
                    .json(&json!({}))
                    .timeout(Duration::from_secs(3));
                if !admin_token.is_empty() {
                    req = req.bearer_auth(&admin_token);
                }
                let _ = req.send().await;
            });
        }

        info!(
            "ENGRAM HTTP TTS server listening on http://{} (public LAN WAV only)",
            tts_actual
        );
        info!(
            "ENGRAM HTTP Admin server listening on http://{} (auth={})",
            admin_actual,
            if self.app_state.config.server.admin_token.is_empty() {
                "open-loopback"
            } else {
                "bearer"
            }
        );
        Ok(())
    }

    pub async fn stop(&self) {
        if let Some(h) = self.reaper_task.lock().await.take() {
            h.abort();
            let _ = h.await;
        }
        if let Some(tx) = self.shutdown_admin.lock().await.take() {
            let _ = tx.send(());
        }
        if let Some(tx) = self.shutdown_tts.lock().await.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.admin_task.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), h).await;
        }
        if let Some(h) = self.tts_task.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), h).await;
        }
    }
}

fn token_matches(expected: &str, provided: &str) -> bool {
    !provided.is_empty()
        && provided.len() == expected.len()
        && bool::from(provided.as_bytes().ct_eq(expected.as_bytes()))
}

fn is_bearer_authorized(headers: &HeaderMap, expected: &str) -> bool {
    let expected = expected.trim();
    if expected.is_empty() {
        return true;
    }
    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim)
        .unwrap_or("");
    token_matches(expected, provided)
}

async fn admin_auth_middleware(
    State(state): State<ServerAppState>,
    req: Request,
    next: Next,
) -> Response {
    let expected = state.config.server.admin_token.expose().trim();
    if !is_bearer_authorized(req.headers(), expected) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))],
            Json(json!({ "ok": false, "error": "unauthorized" })),
        )
            .into_response();
    }
    next.run(req).await
}

async fn handle_tts_not_found() -> Response {
    (StatusCode::NOT_FOUND, "Not found").into_response()
}

async fn handle_healthz(State(state): State<ServerAppState>) -> Response {
    Json(json!({
        "status": "ok",
        "service": "engram-core",
        "fsm_state": state.state_store.fsm_state(),
    }))
    .into_response()
}

async fn handle_dashboard() -> Response {
    let html = [
        Path::new("web/dist/index.html"),
        Path::new("/app/web/dist/index.html"),
    ]
    .iter()
    .find_map(|p| std::fs::read_to_string(p).ok())
    .unwrap_or_else(|| EMBEDDED_INDEX_HTML.to_string());

    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        html,
    )
        .into_response()
}

async fn handle_asset(AxumPath(file): AxumPath<String>) -> Response {
    if file.is_empty() || file.contains("..") || file.contains('/') || file.contains('\\') {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }

    let content_type = if file.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if file.ends_with(".js") || file.ends_with(".mjs") {
        "application/javascript; charset=utf-8"
    } else if file.ends_with(".svg") {
        "image/svg+xml"
    } else if file.ends_with(".png") {
        "image/png"
    } else if file.ends_with(".woff2") {
        "font/woff2"
    } else if file.ends_with(".json") || file.ends_with(".map") {
        "application/json; charset=utf-8"
    } else {
        "application/octet-stream"
    };

    let disk_local = format!("web/dist/assets/{file}");
    let disk_app = format!("/app/web/dist/assets/{file}");
    let body: Option<Vec<u8>> = [Path::new(&disk_local), Path::new(&disk_app)]
        .iter()
        .find_map(|p| std::fs::read(p).ok())
        .or_else(|| match file.as_str() {
            "styles.css" => Some(EMBEDDED_STYLES_CSS.as_bytes().to_vec()),
            "app.js" => Some(EMBEDDED_APP_JS.as_bytes().to_vec()),
            _ => None,
        });

    let Some(bytes) = body else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };

    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static(content_type),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        bytes,
    )
        .into_response()
}

async fn handle_readyz(State(state): State<ServerAppState>) -> Response {
    let report = state.state_store.readiness_report();
    let ready = report["ready"].as_bool().unwrap_or(false);
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(report),
    )
        .into_response()
}

#[derive(Deserialize)]
struct StatusQuery {
    demo: Option<String>,
}

fn public_config_value(state: &ServerAppState) -> Value {
    let mut val = state.config.to_public_value();
    let (oc_set, ali_set, ws_id, _) = state.state_store.opencode_credentials_status();
    if let Some(oc) = val.get_mut("opencode").and_then(Value::as_object_mut) {
        oc.insert(
            "api_key".to_string(),
            Value::String(if oc_set { "***" } else { "" }.to_string()),
        );
        oc.insert("workspace_id".to_string(), Value::String(ws_id));
    }
    if let Some(voice) = val.get_mut("voice").and_then(Value::as_object_mut) {
        voice.insert(
            "realtime_api_key".to_string(),
            Value::String(if ali_set { "***" } else { "" }.to_string()),
        );
    }
    val
}

async fn enrich_dialogue_telemetry(
    state: &ServerAppState,
    dialogue_obj: &mut serde_json::Map<String, Value>,
) {
    let consolidator = state.memory_consolidator.read().await.clone();
    let consolidating = consolidator.as_ref().is_some_and(|c| c.is_running());
    dialogue_obj.insert("consolidating".into(), json!(consolidating));

    let fsm = state.dialogue_fsm.read().await.clone();
    if let Some(fsm) = fsm {
        if let Some(row) = fsm.active_thread_row().await {
            let effective_tokens = VoiceThreadLifecycleState::from(&row).effective_tokens();
            let now_ms = chrono::Utc::now().timestamp_millis();
            let idle_sec = row.last_user_turn_at_ms.map(|last| {
                ((now_ms.saturating_sub(last).max(0) as f64) / 100.0).round() / 10.0
            });
            dialogue_obj.insert("voice_thread_id".into(), json!(row.id));
            dialogue_obj.insert("thread_turns".into(), json!(row.dialogue_turns));
            dialogue_obj.insert("thread_effective_tokens".into(), json!(effective_tokens));
            if let Some(idle) = idle_sec {
                dialogue_obj.insert("thread_idle_sec".into(), json!(idle));
            }
        }
        if let Some(db) = fsm.db() {
            if let Ok(pending_msgs) = db
                .count_pending_memory_messages(MAX_CONSOLIDATION_ATTEMPTS)
                .await
            {
                let pending_turns = pending_msgs.div_ceil(2).min(u32::MAX as usize) as u32;
                dialogue_obj.insert("pending_memory_turns".into(), json!(pending_turns));
            }
            if let Ok(Some(last_ms)) = db.last_consolidated_at_ms().await {
                dialogue_obj.insert("last_consolidated_at_ms".into(), json!(last_ms));
            }
        }
    }
}

async fn handle_status(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
) -> Response {
    let mut payload = state.state_store.snapshot(
        q.demo.as_deref(),
        Some(public_config_value(&state)),
        !state.config.server.admin_token.is_empty(),
    );
    let is_demo = q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode;
    if !is_demo {
        if let Some(dialogue_obj) = payload.get_mut("dialogue").and_then(Value::as_object_mut) {
            enrich_dialogue_telemetry(&state, dialogue_obj).await;
        }
    }
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(payload),
    )
        .into_response()
}

fn led_sse_event(panel: &LedPanelState) -> Event {
    let data = serde_json::to_string(panel).unwrap_or_else(|_| "{}".to_string());
    Event::default().event("led_state").data(data)
}

fn led_live_sse_event(active: bool) -> Event {
    let data = serde_json::json!({ "active": active }).to_string();
    Event::default().event("led_live").data(data)
}

fn led_frame_sse_event(frame: &[u8; LED_FRAME_BYTES]) -> Event {
    let encoded = base64::engine::general_purpose::STANDARD.encode(frame);
    Event::default().event("led_frame").data(encoded)
}

struct LedSseState {
    panel_rx: broadcast::Receiver<LedPanelState>,
    panel_seq: u64,
    hub_sub: LedFrameSubscription,
    last_live_active: bool,
    last_frame_seq: u64,
    pending_events: VecDeque<Event>,
}

async fn handle_led_stream(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
) -> Response {
    let is_demo = q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode;
    if is_demo {
        let initial = state.state_store.led_panel_snapshot(q.demo.as_deref());
        let initial_stream =
            stream::once(async move { Ok::<Event, Infallible>(led_sse_event(&initial)) });
        let pending = stream::pending::<Result<Event, Infallible>>();
        let combined = futures_util::StreamExt::chain(initial_stream, pending);
        return (
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Sse::new(combined)
                .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keepalive")),
        )
            .into_response();
    }

    let panel_rx = state.state_store.subscribe_led();
    let initial = state.state_store.led_panel_snapshot(q.demo.as_deref());
    let initial_seq = initial.seq;

    let hub_enabled = state.led_frame_hub.is_enabled();
    let mut hub_sub = state.led_frame_hub.subscribe();
    let initial_live = hub_sub.snapshot();
    let mut initial_events = Vec::with_capacity(3);
    initial_events.push(Ok::<Event, Infallible>(led_sse_event(&initial)));
    if hub_enabled {
        initial_events.push(Ok::<Event, Infallible>(led_live_sse_event(
            initial_live.active,
        )));
        if initial_live.active {
            if let Some(frame) = &initial_live.frame {
                initial_events.push(Ok::<Event, Infallible>(led_frame_sse_event(frame)));
            }
        }
    }

    let sse_state = LedSseState {
        panel_rx,
        panel_seq: initial_seq,
        hub_sub,
        last_live_active: initial_live.active,
        last_frame_seq: initial_live.seq,
        pending_events: VecDeque::new(),
    };

    let initial_stream = stream::iter(initial_events);
    let updates = stream::unfold(sse_state, |mut st| async move {
        if let Some(ev) = st.pending_events.pop_front() {
            return Some((Ok::<Event, Infallible>(ev), st));
        }
        loop {
            tokio::select! {
                res = st.panel_rx.recv() => {
                    match res {
                        Ok(panel) => {
                            if panel.seq <= st.panel_seq {
                                continue;
                            }
                            st.panel_seq = panel.seq;
                            return Some((Ok::<Event, Infallible>(led_sse_event(&panel)), st));
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return None,
                    }
                }
                maybe_snap = st.hub_sub.changed() => {
                    let snap = maybe_snap?;
                    if snap.active != st.last_live_active {
                        st.last_live_active = snap.active;
                        st.pending_events.push_back(led_live_sse_event(snap.active));
                    }
                    if snap.active && snap.seq != st.last_frame_seq {
                        if let Some(frame) = &snap.frame {
                            st.last_frame_seq = snap.seq;
                            st.pending_events.push_back(led_frame_sse_event(frame));
                        }
                    }
                    if let Some(ev) = st.pending_events.pop_front() {
                        return Some((Ok::<Event, Infallible>(ev), st));
                    }
                }
            }
        }
    });
    let combined = futures_util::StreamExt::chain(initial_stream, updates);

    (
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Sse::new(combined)
            .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keepalive")),
    )
        .into_response()
}

fn activity_sse_event(name: &str, payload: &impl serde::Serialize) -> Event {
    let data = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    Event::default().event(name).data(data)
}

fn spawn_activity_coalescer(
    rx: broadcast::Receiver<ActivityEvent>,
    initial_snapshot: Value,
    coalesce_window: Duration,
) -> mpsc::Receiver<Result<Event, Infallible>> {
    spawn_activity_coalescer_with_handle(rx, initial_snapshot, coalesce_window).0
}

fn spawn_activity_coalescer_with_handle(
    mut rx: broadcast::Receiver<ActivityEvent>,
    initial_snapshot: Value,
    coalesce_window: Duration,
) -> (mpsc::Receiver<Result<Event, Infallible>>, JoinHandle<()>) {
    let (out_tx, out_rx) = mpsc::channel::<Result<Event, Infallible>>(64);
    let handle = tokio::spawn(async move {
        if out_tx
            .send(Ok(activity_sse_event("snapshot", &initial_snapshot)))
            .await
            .is_err()
        {
            return;
        }

        let mut pending_active_turn: Option<Option<ActiveTurnSnapshot>> = None;
        let mut pending_tasks: Option<Vec<BackgroundTaskRecord>> = None;
        let mut pending_watches: Option<Vec<T3WatchRecord>> = None;
        let mut pending_approvals: Option<Vec<ApprovalRecord>> = None;
        let mut pending_user_inputs: Option<Vec<UserInputRequestRecord>> = None;
        let mut flush_deadline: Option<tokio::time::Instant> = None;

        loop {
            let sleep_fut = async {
                match flush_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                _ = out_tx.closed() => break,
                recv_res = rx.recv() => {
                    match recv_res {
                        Ok(ActivityEvent::TranscriptAppend(entry)) => {
                            if let Some(turn) = pending_active_turn.take() {
                                if out_tx.send(Ok(activity_sse_event("active_turn", &turn))).await.is_err() {
                                    break;
                                }
                            }
                            if out_tx.send(Ok(activity_sse_event("transcript_append", &entry))).await.is_err() {
                                break;
                            }
                        }
                        Ok(ActivityEvent::ActiveTurn(None)) => {
                            pending_active_turn = None;
                            if out_tx.send(Ok(activity_sse_event("active_turn", &Option::<ActiveTurnSnapshot>::None))).await.is_err() {
                                break;
                            }
                        }
                        Ok(ActivityEvent::ActiveTurn(Some(turn))) => {
                            pending_active_turn = Some(Some(turn));
                            flush_deadline.get_or_insert_with(|| tokio::time::Instant::now() + coalesce_window);
                        }
                        Ok(ActivityEvent::Tasks(tasks)) => {
                            pending_tasks = Some(tasks);
                            flush_deadline.get_or_insert_with(|| tokio::time::Instant::now() + coalesce_window);
                        }
                        Ok(ActivityEvent::T3Watches(watches)) => {
                            pending_watches = Some(watches);
                            flush_deadline.get_or_insert_with(|| tokio::time::Instant::now() + coalesce_window);
                        }
                        Ok(ActivityEvent::Approvals(approvals)) => {
                            pending_approvals = Some(approvals);
                            flush_deadline.get_or_insert_with(|| tokio::time::Instant::now() + coalesce_window);
                        }
                        Ok(ActivityEvent::UserInputs(user_inputs)) => {
                            pending_user_inputs = Some(user_inputs);
                            flush_deadline.get_or_insert_with(|| tokio::time::Instant::now() + coalesce_window);
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            pending_active_turn = None;
                            pending_tasks = None;
                            pending_watches = None;
                            pending_approvals = None;
                            pending_user_inputs = None;
                            flush_deadline = None;
                            if out_tx.send(Ok(activity_sse_event("resync", &json!({ "reason": "lagged" })))).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = sleep_fut => {
                    flush_deadline = None;
                    if let Some(turn) = pending_active_turn.take() {
                        if out_tx.send(Ok(activity_sse_event("active_turn", &turn))).await.is_err() {
                            break;
                        }
                    }
                    if let Some(tasks) = pending_tasks.take() {
                        if out_tx.send(Ok(activity_sse_event("tasks", &tasks))).await.is_err() {
                            break;
                        }
                    }
                    if let Some(watches) = pending_watches.take() {
                        if out_tx.send(Ok(activity_sse_event("t3_watches", &watches))).await.is_err() {
                            break;
                        }
                    }
                    if let Some(approvals) = pending_approvals.take() {
                        if out_tx.send(Ok(activity_sse_event("approvals", &approvals))).await.is_err() {
                            break;
                        }
                    }
                    if let Some(user_inputs) = pending_user_inputs.take() {
                        if out_tx.send(Ok(activity_sse_event("user_inputs", &user_inputs))).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });
    (out_rx, handle)
}

async fn handle_activity_stream(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
) -> Response {
    let is_demo = q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode;
    let mut initial = state.state_store.activity_snapshot(q.demo.as_deref());
    if !is_demo {
        if let Some(dialogue_obj) = initial.get_mut("dialogue").and_then(Value::as_object_mut) {
            enrich_dialogue_telemetry(&state, dialogue_obj).await;
        }
    }
    if is_demo {
        let initial_stream = stream::once(async move {
            Ok::<Event, Infallible>(activity_sse_event("snapshot", &initial))
        });
        let pending = stream::pending::<Result<Event, Infallible>>();
        let combined = futures_util::StreamExt::chain(initial_stream, pending);
        return (
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Sse::new(combined)
                .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keepalive")),
        )
            .into_response();
    }

    let rx = state.state_store.subscribe_activity();
    let out_rx = spawn_activity_coalescer(rx, initial, Duration::from_millis(160));
    let event_stream = stream::unfold(out_rx, |mut rx| async move {
        rx.recv().await.map(|ev| (ev, rx))
    });

    (
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Sse::new(event_stream)
            .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keepalive")),
    )
        .into_response()
}

#[derive(Debug, Default, Deserialize)]
struct LogsQuery {
    demo: Option<String>,
    source: Option<String>,
    level: Option<String>,
    q: Option<String>,
    after_seq: Option<u64>,
    limit: Option<usize>,
}

fn validate_log_source(raw: Option<&str>) -> Result<String, Response> {
    let source = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("core")
        .to_ascii_lowercase();
    if AVAILABLE_LOG_SOURCES.contains(&source.as_str()) {
        Ok(source)
    } else {
        Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": format!("unsupported_source: {source}"),
                "available_sources": AVAILABLE_LOG_SOURCES,
            })),
        )
            .into_response())
    }
}

fn build_log_filter(q: &LogsQuery, source: &str, default_limit: usize) -> LogQueryFilter {
    let min_level = q
        .level
        .as_deref()
        .and_then(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
                None
            } else {
                LogSeverity::parse(trimmed)
            }
        });
    LogQueryFilter {
        min_level,
        query: q.q.clone(),
        after_seq: q.after_seq,
        limit: Some(q.limit.unwrap_or(default_limit)),
        source: Some(source.to_string()),
    }
}

async fn handle_logs(
    State(state): State<ServerAppState>,
    Query(q): Query<LogsQuery>,
) -> Response {
    let source = match validate_log_source(q.source.as_deref()) {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let is_demo = q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode;
    let filter = build_log_filter(&q, &source, 500);

    if is_demo {
        let all = demo_log_entries();
        let total_buffered = all.len();
        let latest_seq = all.last().map(|e| e.seq).unwrap_or(0);
        let entries = filter_log_entries(all.iter(), &filter, DEFAULT_LOG_BUFFER_CAPACITY);
        return (
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({
                "ok": true,
                "source": source,
                "available_sources": AVAILABLE_LOG_SOURCES,
                "log_level": state.config.server.log_level,
                "capacity": DEFAULT_LOG_BUFFER_CAPACITY,
                "total_buffered": total_buffered,
                "latest_seq": latest_seq,
                "entries": entries,
            })),
        )
            .into_response();
    }

    let snap = state.log_buffer.snapshot(&filter);
    (
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({
            "ok": true,
            "source": source,
            "available_sources": AVAILABLE_LOG_SOURCES,
            "log_level": state.config.server.log_level,
            "capacity": snap.capacity,
            "total_buffered": snap.total_buffered,
            "latest_seq": snap.latest_seq,
            "entries": snap.entries,
        })),
    )
        .into_response()
}

async fn handle_logs_stream(
    State(state): State<ServerAppState>,
    Query(q): Query<LogsQuery>,
) -> Response {
    let source = match validate_log_source(q.source.as_deref()) {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let is_demo = q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode;
    let limit = q.limit.unwrap_or(400).clamp(1, state.log_buffer.capacity());

    let sse_headers = [
        (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        (
            header::HeaderName::from_static("x-accel-buffering"),
            HeaderValue::from_static("no"),
        ),
    ];

    if is_demo {
        let all = demo_log_entries();
        let total_buffered = all.len();
        let latest_seq = all.last().map(|e| e.seq).unwrap_or(0);
        let filter = LogQueryFilter {
            limit: Some(limit),
            source: Some(source.clone()),
            ..Default::default()
        };
        let entries = filter_log_entries(all.iter(), &filter, DEFAULT_LOG_BUFFER_CAPACITY);
        let initial_payload = json!({
            "source": source,
            "available_sources": AVAILABLE_LOG_SOURCES,
            "log_level": state.config.server.log_level,
            "capacity": DEFAULT_LOG_BUFFER_CAPACITY,
            "total_buffered": total_buffered,
            "latest_seq": latest_seq,
            "entries": entries,
        });
        let initial_stream = stream::once(async move {
            Ok::<Event, Infallible>(
                Event::default()
                    .event("snapshot")
                    .data(initial_payload.to_string()),
            )
        });
        let pending = stream::pending::<Result<Event, Infallible>>();
        let combined = futures_util::StreamExt::chain(initial_stream, pending);
        return (
            sse_headers,
            Sse::new(combined)
                .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keepalive")),
        )
            .into_response();
    }

    // Subscribe before snapshotting so concurrent log events cannot fall through the gap.
    let rx = state.log_buffer.subscribe();
    let snap = state.log_buffer.snapshot(&LogQueryFilter {
        limit: Some(limit),
        source: Some(source.clone()),
        ..Default::default()
    });
    let initial_last_seq = snap.latest_seq;
    let initial_payload = json!({
        "source": source,
        "available_sources": AVAILABLE_LOG_SOURCES,
        "log_level": state.config.server.log_level,
        "capacity": snap.capacity,
        "total_buffered": snap.total_buffered,
        "latest_seq": snap.latest_seq,
        "entries": snap.entries,
    });

    let initial_stream = stream::once(async move {
        Ok::<Event, Infallible>(
            Event::default()
                .event("snapshot")
                .data(initial_payload.to_string()),
        )
    });

    let stream_source = source.clone();
    let live_stream = stream::unfold(
        (rx, initial_last_seq, stream_source),
        |(mut rx, mut last_seq, stream_source)| async move {
            loop {
                match rx.recv().await {
                    Ok(entry) => {
                        if entry.seq <= last_seq {
                            continue;
                        }
                        if !entry.source.eq_ignore_ascii_case(&stream_source) {
                            continue;
                        }
                        last_seq = entry.seq;
                        let data =
                            serde_json::to_string(&entry).unwrap_or_else(|_| "{}".to_string());
                        return Some((
                            Ok::<Event, Infallible>(Event::default().event("log").data(data)),
                            (rx, last_seq, stream_source),
                        ));
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        return Some((
                            Ok::<Event, Infallible>(
                                Event::default()
                                    .event("lagged")
                                    .data(json!({ "skipped": skipped }).to_string()),
                            ),
                            (rx, last_seq, stream_source),
                        ));
                    }
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        },
    );

    let combined = futures_util::StreamExt::chain(initial_stream, live_stream);
    (
        sse_headers,
        Sse::new(combined)
            .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keepalive")),
    )
        .into_response()
}

fn validate_led_patch(patch: &LedPatch, current: &LedPanelState) -> Result<(), String> {
    if let Some(b) = patch.brightness {
        if !b.is_finite() || !(0.0..=1.0).contains(&b) {
            return Err("brightness must be between 0.0 and 1.0".to_string());
        }
    }
    if let Some(rgb) = patch.rgb {
        if rgb.iter().any(|c| !c.is_finite() || !(0.0..=1.0).contains(c)) {
            return Err("rgb components must be between 0.0 and 1.0".to_string());
        }
    }
    if let Some(speed) = patch.led_speed {
        if !speed.is_finite() || speed < current.led_speed_min || speed > current.led_speed_max {
            return Err(format!(
                "led_speed must be between {} and {}",
                current.led_speed_min, current.led_speed_max
            ));
        }
    }
    if let Some(fx) = &patch.effect {
        if !current.available_effects.iter().any(|e| e == fx) {
            return Err(format!("unsupported effect: {fx}"));
        }
    }
    if let Some(mv) = &patch.music_visualization {
        if !current
            .available_music_visualizations
            .iter()
            .any(|v| v == mv)
        {
            return Err(format!("unsupported music_visualization: {mv}"));
        }
    }
    if let Some(vars) = &patch.vars {
        if !vars.is_object() {
            return Err("vars must be a JSON object".to_string());
        }
        if !current.engine_available {
            return Err("vars requires station led_engine (currently unavailable)".to_string());
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct VoiceModeRequest {
    mode: String,
}

async fn handle_voice_mode(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<VoiceModeRequest>, JsonRejection>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }
    let Json(req) = match body {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };

    let mode = match req.mode.trim() {
        "local" => VoicePipelineMode::Local,
        "realtime" | "codex_realtime" | "codex-realtime" => VoicePipelineMode::Realtime,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "invalid_mode" })),
            )
                .into_response();
        }
    };

    if mode == VoicePipelineMode::Realtime && !state.state_store.is_alibaba_api_key_set() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": "Alibaba Cloud API key is required for Realtime voice mode. Configure voice.realtime.api_key in Services & Account."
            })),
        )
            .into_response();
    }

    let fsm_opt = state.dialogue_fsm.read().await.clone();
    let Some(fsm) = fsm_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "dialogue_fsm_unavailable" })),
        )
            .into_response();
    };

    fsm.set_pipeline_mode(mode).await;
    if let Err(err) = save_voice_settings(
        &state.config.voice.voice_settings_file,
        &VoiceSettings {
            pipeline_mode: mode,
        },
    ) {
        warn!(
            "Failed to persist voice settings to {}: {err}",
            state.config.voice.voice_settings_file.display()
        );
    }
    let snap = state.state_store.snapshot(None, None, false);
    Json(json!({ "ok": true, "voice": snap["voice"] })).into_response()
}

#[derive(Deserialize)]
struct VoiceOutputGainRequest {
    output_gain: f64,
}

async fn handle_voice_output_gain_get(State(state): State<ServerAppState>) -> Response {
    let gain = if let Some(fsm) = state.dialogue_fsm.read().await.clone() {
        fsm.realtime_output_gain().await
    } else {
        *state.realtime_output_gain.read().await
    };
    Json(json!({
        "ok": true,
        "output_gain": gain,
        "min": crate::config::MIN_REALTIME_OUTPUT_GAIN,
        "max": crate::config::MAX_REALTIME_OUTPUT_GAIN,
    }))
    .into_response()
}

async fn handle_voice_output_gain_post(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<VoiceOutputGainRequest>, JsonRejection>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }
    let Json(req) = match body {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };
    let validated = match crate::config::validate_realtime_output_gain(req.output_gain) {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
    };

    let yaml_path = match state.yaml_config_path.read().await.clone() {
        Some(p) => p,
        None => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": "yaml_config_path_not_configured" })),
            )
                .into_response();
        }
    };

    {
        let _guard = state.yaml_write_lock.lock().await;
        if let Err(err) =
            crate::yaml_config::update_yaml_realtime_output_gain(&yaml_path, f64::from(validated))
        {
            warn!(
                "Failed to persist voice.realtime.output_gain to {}: {err}",
                yaml_path.display()
            );
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": format!("yaml_write_failed: {err}") })),
            )
                .into_response();
        }
    }

    *state.realtime_output_gain.write().await = validated;
    let fsm = state.dialogue_fsm.read().await.clone();
    let (applied, applied_live) = if let Some(ref f) = fsm {
        (f.set_realtime_output_gain(validated).await, true)
    } else {
        state.state_store.update_voice(|v| {
            v.realtime_output_gain = validated;
        });
        (validated, false)
    };

    Json(json!({
        "ok": true,
        "output_gain": applied,
        "applied_live": applied_live,
    }))
    .into_response()
}

#[derive(Deserialize, Default)]
struct VoiceLocalVadPatchRequest {
    threshold: Option<f64>,
    min_speech_ms: Option<u32>,
    silence_end_ms: Option<u32>,
    no_speech_timeout_sec: Option<f64>,
    max_utterance_sec: Option<f64>,
}

#[derive(Deserialize, Default)]
struct VoiceLocalSttPatchRequest {
    engine: Option<String>,
    model: Option<String>,
    quantization: Option<String>,
}

#[derive(Deserialize, Default)]
struct VoiceLocalTtsChunkerPatchRequest {
    min_first_chars: Option<usize>,
    min_first_words: Option<usize>,
    min_next_chars: Option<usize>,
    clause_split_chars: Option<usize>,
    short_message_max_chars: Option<usize>,
}

#[derive(Deserialize, Default)]
struct VoiceLocalTtsSilenceTrimPatchRequest {
    threshold: Option<f64>,
    lead_pad_ms: Option<u32>,
    trail_pad_ms: Option<u32>,
    fade_ms: Option<u32>,
}

#[derive(Deserialize, Default)]
struct VoiceLocalTtsPatchRequest {
    engine: Option<String>,
    voice: Option<String>,
    speaker: Option<String>,
    speed: Option<f64>,
    steps: Option<u32>,
    sample_rate: Option<u32>,
    normalization: Option<String>,
    chunker: Option<VoiceLocalTtsChunkerPatchRequest>,
    silence_trim: Option<VoiceLocalTtsSilenceTrimPatchRequest>,
}

#[derive(Deserialize)]
struct VoiceLocalSettingsPatchRequest {
    vad: Option<VoiceLocalVadPatchRequest>,
    stt: Option<VoiceLocalSttPatchRequest>,
    tts: Option<VoiceLocalTtsPatchRequest>,
}

async fn handle_voice_local_settings_get(State(state): State<ServerAppState>) -> Response {
    let settings = if let Some(fsm) = state.dialogue_fsm.read().await.clone() {
        fsm.local_voice_settings().await
    } else {
        state.local_voice_settings.read().await.clone()
    };
    Json(json!({ "ok": true, "settings": settings })).into_response()
}

async fn handle_voice_local_settings_post(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<VoiceLocalSettingsPatchRequest>, JsonRejection>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }
    let Json(req) = match body {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };

    let fsm = state.dialogue_fsm.read().await.clone();
    let current = if let Some(ref f) = fsm {
        f.local_voice_settings().await
    } else {
        state.local_voice_settings.read().await.clone()
    };

    let mut next = current.clone();
    let mut yaml_patch = crate::yaml_config::YamlVoiceLocalPatch::default();
    let mut any_field = false;

    if let Some(vad) = req.vad {
        if let Some(v) = vad.threshold {
            next.vad.threshold = v;
            yaml_patch.vad_threshold = Some(v);
            any_field = true;
        }
        if let Some(v) = vad.min_speech_ms {
            next.vad.min_speech_ms = v;
            yaml_patch.vad_min_speech_ms = Some(v);
            any_field = true;
        }
        if let Some(v) = vad.silence_end_ms {
            next.vad.silence_end_ms = v;
            yaml_patch.vad_silence_end_ms = Some(v);
            any_field = true;
        }
        if let Some(v) = vad.no_speech_timeout_sec {
            next.vad.no_speech_timeout_sec = v;
            yaml_patch.vad_no_speech_timeout_sec = Some(v);
            any_field = true;
        }
        if let Some(v) = vad.max_utterance_sec {
            next.vad.max_utterance_sec = v;
            yaml_patch.vad_max_utterance_sec = Some(v);
            any_field = true;
        }
    }
    if let Some(stt) = req.stt {
        if let Some(v) = stt.engine {
            let trimmed = v.trim().to_string();
            next.stt.engine = trimmed.clone();
            yaml_patch.stt_engine = Some(trimmed);
            any_field = true;
        }
        if let Some(v) = stt.model {
            let trimmed = v.trim().to_string();
            next.stt.model = trimmed.clone();
            yaml_patch.stt_model = Some(trimmed);
            any_field = true;
        }
        if let Some(v) = stt.quantization {
            let trimmed = v.trim().to_string();
            next.stt.quantization = trimmed.clone();
            yaml_patch.stt_quantization = Some(trimmed);
            any_field = true;
        }
    }
    if let Some(tts) = req.tts {
        if let Some(v) = tts.engine {
            let trimmed = v.trim().to_string();
            next.tts.engine = trimmed.clone();
            yaml_patch.tts_engine = Some(trimmed);
            any_field = true;
        }
        if let Some(v) = tts.voice {
            let trimmed = v.trim().to_string();
            next.tts.voice = trimmed.clone();
            yaml_patch.tts_voice = Some(trimmed);
            any_field = true;
        }
        if let Some(v) = tts.speaker {
            let trimmed = v.trim().to_string();
            next.tts.speaker = trimmed.clone();
            yaml_patch.tts_speaker = Some(trimmed);
            any_field = true;
        }
        if let Some(v) = tts.speed {
            next.tts.speed = v;
            yaml_patch.tts_speed = Some(v);
            any_field = true;
        }
        if let Some(v) = tts.steps {
            next.tts.steps = v;
            yaml_patch.tts_steps = Some(v);
            any_field = true;
        }
        if let Some(v) = tts.sample_rate {
            next.tts.sample_rate = v;
            yaml_patch.tts_sample_rate = Some(v);
            any_field = true;
        }
        if let Some(v) = tts.normalization {
            let trimmed = v.trim();
            let Some(mode) = crate::config::TtsNormalizationMode::parse(trimmed) else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": "invalid_tts_normalization" })),
                )
                    .into_response();
            };
            next.tts.normalization = mode;
            yaml_patch.tts_normalization = Some(mode.as_str().to_string());
            any_field = true;
        }
        if let Some(ch) = tts.chunker {
            if let Some(v) = ch.min_first_chars {
                next.tts.chunker.min_first_chars = v;
                yaml_patch.tts_chunker_min_first_chars = Some(v);
                any_field = true;
            }
            if let Some(v) = ch.min_first_words {
                next.tts.chunker.min_first_words = v;
                yaml_patch.tts_chunker_min_first_words = Some(v);
                any_field = true;
            }
            if let Some(v) = ch.min_next_chars {
                next.tts.chunker.min_next_chars = v;
                yaml_patch.tts_chunker_min_next_chars = Some(v);
                any_field = true;
            }
            if let Some(v) = ch.clause_split_chars {
                next.tts.chunker.clause_split_chars = v;
                yaml_patch.tts_chunker_clause_split_chars = Some(v);
                any_field = true;
            }
            if let Some(v) = ch.short_message_max_chars {
                next.tts.chunker.short_message_max_chars = v;
                yaml_patch.tts_chunker_short_message_max_chars = Some(v);
                any_field = true;
            }
        }
        if let Some(st) = tts.silence_trim {
            if let Some(v) = st.threshold {
                next.tts.silence_trim.threshold = v;
                yaml_patch.tts_silence_threshold = Some(v);
                any_field = true;
            }
            if let Some(v) = st.lead_pad_ms {
                next.tts.silence_trim.lead_pad_ms = v;
                yaml_patch.tts_silence_lead_pad_ms = Some(v);
                any_field = true;
            }
            if let Some(v) = st.trail_pad_ms {
                next.tts.silence_trim.trail_pad_ms = v;
                yaml_patch.tts_silence_trail_pad_ms = Some(v);
                any_field = true;
            }
            if let Some(v) = st.fade_ms {
                next.tts.silence_trim.fade_ms = v;
                yaml_patch.tts_silence_fade_ms = Some(v);
                any_field = true;
            }
        }
    }

    if !any_field {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "no_fields_to_update" })),
        )
            .into_response();
    }

    next.normalize();
    if let Err(err) = next.validate() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": err })),
        )
            .into_response();
    }

    let yaml_path = match state.yaml_config_path.read().await.clone() {
        Some(p) => p,
        None => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": "yaml_config_path_not_configured" })),
            )
                .into_response();
        }
    };

    {
        let _guard = state.yaml_write_lock.lock().await;
        if let Err(err) =
            crate::yaml_config::update_yaml_voice_local_settings(&yaml_path, &yaml_patch)
        {
            warn!(
                "Failed to persist local voice settings to {}: {err}",
                yaml_path.display()
            );
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": format!("yaml_write_failed: {err}") })),
            )
                .into_response();
        }
    }

    let stt_or_tts_changed = current.stt_or_tts_changed(&next);
    *state.local_voice_settings.write().await = next.clone();
    let applied_live = if let Some(ref f) = fsm {
        f.update_local_voice_settings(&next).await;
        true
    } else {
        false
    };

    let (restart_required, reload_error): (bool, Option<String>) = if stt_or_tts_changed {
        if let Some(ref f) = fsm {
            match f.ml_backend().reload_config(&next).await {
                Ok(rep) => {
                    state.state_store.update_voice(|v| {
                        v.stt_engine = rep.stt.engine.clone();
                        v.stt_available = rep.stt.available;
                        v.stt_detail = rep.stt.detail.clone();
                        v.tts_engine = rep.tts.engine.clone();
                        v.tts_available = rep.tts.available;
                        v.tts_detail = rep.tts.detail.clone();
                    });
                    (false, None)
                }
                Err(err) => {
                    warn!("ML worker hot-reload failed after saving engram.yaml: {err}");
                    (
                        true,
                        Some(crate::state::truncate_utf8_bytes(&err.to_string(), 240)),
                    )
                }
            }
        } else {
            (true, Some("ml_worker_not_attached".to_string()))
        }
    } else {
        (false, None)
    };

    let mut resp = json!({
        "ok": true,
        "settings": next,
        "restart_required": restart_required,
        "applied_live": applied_live,
    });
    if let Some(err) = reload_error {
        resp["reload_error"] = json!(err);
    }
    Json(resp).into_response()
}

async fn handle_dialogue_settings_get(State(state): State<ServerAppState>) -> Response {
    let settings = if let Some(fsm) = state.dialogue_fsm.read().await.clone() {
        fsm.dialogue_settings().await
    } else {
        load_dialogue_settings(
            &state.config.dialogue.dialogue_settings_file,
            DialogueRuntimeSettings::from_dialogue_config(&state.config.dialogue),
        )
    };
    Json(json!({ "ok": true, "settings": settings })).into_response()
}

async fn handle_dialogue_settings_post(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }
    let Json(raw_body) = match body {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };
    let incoming = match raw_body {
        Value::Object(map) => map,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "invalid_json: expected object" })),
            )
                .into_response();
        }
    };
    let current = if let Some(fsm) = state.dialogue_fsm.read().await.clone() {
        fsm.dialogue_settings().await
    } else {
        load_dialogue_settings(
            &state.config.dialogue.dialogue_settings_file,
            DialogueRuntimeSettings::from_dialogue_config(&state.config.dialogue),
        )
    };
    let mut merged = match serde_json::to_value(current) {
        Ok(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    for (k, v) in incoming {
        merged.insert(k, v);
    }
    let settings: DialogueRuntimeSettings = match serde_json::from_value(Value::Object(merged)) {
        Ok(s) => s,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };
    if let Err(err) = settings.validate() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": err })),
        )
            .into_response();
    }
    if let Err(err) = save_dialogue_settings(&state.config.dialogue.dialogue_settings_file, &settings)
    {
        warn!(
            "Failed to persist dialogue settings to {}: {err}",
            state.config.dialogue.dialogue_settings_file.display()
        );
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": format!("persist_failed: {err}") })),
        )
            .into_response();
    }
    if let Some(fsm) = state.dialogue_fsm.read().await.clone() {
        fsm.set_dialogue_settings(settings).await;
    }
    if let Some(queue) = state.notification_queue.read().await.clone() {
        queue.set_timings(
            settings.notify_idle_silence_sec,
            settings.notify_coalesce_window_sec,
        );
    }
    if let Some(pulsar) = state.pulsar_bridge.read().await.clone() {
        pulsar
            .ensure_follow_up_duration(settings.follow_up_max_sec.ceil())
            .await;
    }
    Json(json!({ "ok": true, "settings": settings })).into_response()
}

#[derive(Debug, Default, Deserialize)]
struct LedCatalogQuery {
    #[serde(default)]
    demo: Option<String>,
    #[serde(default)]
    include_source: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct PutLedEffectRequest {
    source: String,
}

fn led_engine_error_response(err: LedEngineError) -> Response {
    let (status, msg) = match err {
        LedEngineError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
        LedEngineError::NotFound(m) => (StatusCode::NOT_FOUND, m),
        LedEngineError::Conflict(m) => (StatusCode::CONFLICT, m),
        LedEngineError::PayloadTooLarge(m) => (StatusCode::PAYLOAD_TOO_LARGE, m),
        LedEngineError::Unconfigured => (
            StatusCode::SERVICE_UNAVAILABLE,
            "led_engine_unconfigured".to_string(),
        ),
        LedEngineError::Unavailable(m) => (StatusCode::SERVICE_UNAVAILABLE, m),
    };
    (status, Json(json!({ "ok": false, "error": msg }))).into_response()
}

fn apply_catalog_to_state_store(store: &StateStore, cat: &LedCatalogResponse) {
    let ids = cat.effect_ids();
    let active_fx = if cat.runtime.effect.trim().is_empty() {
        "None".to_string()
    } else {
        cat.runtime.effect.trim().to_string()
    };
    let last_error = cat.last_error.clone();
    store.update_station(|st| {
        st.led_panel.engine_available = true;
        st.led_panel.engine_error = last_error;
        if !ids.is_empty() {
            st.led_panel.available_effects = ids;
        }
        st.led_panel.effect = active_fx;
    });
}

async fn sync_led_catalog(state: &ServerAppState) -> Result<LedCatalogResponse, LedEngineError> {
    match state.led_engine.get_catalog().await {
        Ok(cat) => {
            if let Some(pb) = state.pulsar_bridge.read().await.clone() {
                pb.on_catalog_synced(&cat).await;
            } else {
                apply_catalog_to_state_store(&state.state_store, &cat);
            }
            Ok(cat)
        }
        Err(err) => {
            let err_opt = match &err {
                LedEngineError::Unconfigured => None,
                other => Some(other.to_string()),
            };
            if let Some(pb) = state.pulsar_bridge.read().await.clone() {
                pb.mark_engine_unavailable(err_opt);
            } else {
                state.state_store.update_station(|st| {
                    st.led_panel.engine_available = false;
                    st.led_panel.engine_error = err_opt;
                });
            }
            Err(err)
        }
    }
}

async fn handle_station_led(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<LedPatch>, JsonRejection>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }

    let Json(patch) = match body {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };

    let mut current = state.state_store.led_panel_snapshot(None);
    let needs_refresh = state.led_engine.is_configured()
        && ((patch.vars.is_some() && !current.engine_available)
            || patch
                .effect
                .as_ref()
                .is_some_and(|fx| !current.available_effects.iter().any(|e| e == fx)));
    if needs_refresh {
        let _ = sync_led_catalog(&state).await;
        current = state.state_store.led_panel_snapshot(None);
    }

    if let Err(msg) = validate_led_patch(&patch, &current) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": msg })),
        )
            .into_response();
    }

    let ctrl_opt = state.led_controller.read().await.clone();
    let Some(ctrl) = ctrl_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "station_offline" })),
        )
            .into_response();
    };

    match ctrl.apply_led_patch(&patch).await {
        Ok(()) => {
            let updated = state.state_store.led_panel_snapshot(None);
            (
                StatusCode::OK,
                [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
                Json(json!({ "ok": true, "led_panel": updated })),
            )
                .into_response()
        }
        Err(LedControlError::Offline) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "station_offline" })),
        )
            .into_response(),
        Err(LedControlError::BadRequest(err)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(LedControlError::CommandFailed(err)) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": err })),
        )
            .into_response(),
    }
}

async fn handle_station_led_catalog(
    State(state): State<ServerAppState>,
    Query(q): Query<LedCatalogQuery>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        let panel = state.state_store.led_panel_snapshot(Some("degraded"));
        return (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({
                "ok": true,
                "engine_available": false,
                "runtime": Value::Null,
                "last_error": Value::Null,
                "available_effects": panel.available_effects,
                "effects": [],
                "led_panel": panel,
            })),
        )
            .into_response();
    }

    let include_source = q.include_source.unwrap_or(true);
    match sync_led_catalog(&state).await {
        Ok(mut cat) => {
            if !include_source {
                cat.strip_sources();
            }
            let panel = state.state_store.led_panel_snapshot(None);
            (
                StatusCode::OK,
                [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
                Json(json!({
                    "ok": true,
                    "engine_available": true,
                    "runtime": cat.runtime,
                    "last_error": cat.last_error,
                    "available_effects": panel.available_effects,
                    "effects": cat.effects,
                    "led_panel": panel,
                })),
            )
                .into_response()
        }
        Err(err) => {
            let panel = state.state_store.led_panel_snapshot(None);
            let last_error = match err {
                LedEngineError::Unconfigured => None,
                other => Some(other.to_string()),
            };
            (
                StatusCode::OK,
                [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
                Json(json!({
                    "ok": true,
                    "engine_available": false,
                    "runtime": Value::Null,
                    "last_error": last_error,
                    "available_effects": panel.available_effects,
                    "effects": [],
                    "led_panel": panel,
                })),
            )
                .into_response()
        }
    }
}

async fn handle_station_led_effect_put(
    State(state): State<ServerAppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<PutLedEffectRequest>, JsonRejection>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }
    if let Err(msg) = validate_effect_id(&id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": msg })),
        )
            .into_response();
    }
    let Json(req) = match body {
        Ok(b) => b,
        Err(err) => {
            if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
                return (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    Json(json!({ "ok": false, "error": "request body exceeds 65536 byte limit" })),
                )
                    .into_response();
            }
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };
    if req.source.len() > MAX_EFFECT_SOURCE_BYTES {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": format!("script size ({} bytes) exceeds {} byte limit", req.source.len(), MAX_EFFECT_SOURCE_BYTES)
            })),
        )
            .into_response();
    }
    match state.led_engine.put_effect(&id, &req.source).await {
        Ok(entry) => {
            let _ = sync_led_catalog(&state).await;
            let panel = state.state_store.led_panel_snapshot(None);
            (
                StatusCode::OK,
                [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
                Json(json!({
                    "ok": true,
                    "effect": entry,
                    "led_panel": panel,
                })),
            )
                .into_response()
        }
        Err(err) => led_engine_error_response(err),
    }
}

async fn handle_station_led_effect_delete(
    State(state): State<ServerAppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Query(q): Query<StatusQuery>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }
    if let Err(msg) = validate_effect_id(&id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": msg })),
        )
            .into_response();
    }
    match state.led_engine.delete_effect(&id).await {
        Ok(del) => {
            if let Some(ctrl) = state.led_controller.read().await.clone() {
                ctrl.on_effect_deleted(&id).await;
            }
            if sync_led_catalog(&state).await.is_err() {
                let fallback_fx = if del.runtime.effect.trim().is_empty() {
                    "None".to_string()
                } else {
                    del.runtime.effect.trim().to_string()
                };
                state.state_store.update_station(|st| {
                    st.led_panel.available_effects.retain(|e| e != &id);
                    if st.led_panel.effect == id {
                        st.led_panel.effect = fallback_fx;
                    }
                });
            }
            let panel = state.state_store.led_panel_snapshot(None);
            (
                StatusCode::OK,
                [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
                Json(json!({
                    "ok": true,
                    "deleted": del.deleted,
                    "runtime": del.runtime,
                    "led_panel": panel,
                })),
            )
                .into_response()
        }
        Err(err) => led_engine_error_response(err),
    }
}

async fn handle_station_led_effect_vars_put(
    State(state): State<ServerAppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }
    if let Err(msg) = validate_effect_id(&id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": msg })),
        )
            .into_response();
    }
    let Json(raw) = match body {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };
    let Some(map) = raw.as_object() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "vars must be a JSON object" })),
        )
            .into_response();
    };
    match state.led_engine.put_effect_vars(&id, map).await {
        Ok(res) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({
                "ok": true,
                "id": res.id,
                "vars": res.vars,
                "has_override": res.has_override,
            })),
        )
            .into_response(),
        Err(err) => led_engine_error_response(err),
    }
}

async fn handle_station_led_effect_vars_delete(
    State(state): State<ServerAppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Query(q): Query<StatusQuery>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }
    if let Err(msg) = validate_effect_id(&id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": msg })),
        )
            .into_response();
    }
    match state.led_engine.delete_effect_vars(&id).await {
        Ok(res) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({
                "ok": true,
                "id": res.id,
                "vars": res.vars,
                "has_override": res.has_override,
            })),
        )
            .into_response(),
        Err(err) => led_engine_error_response(err),
    }
}

#[derive(Debug, Deserialize)]
struct MediaControlRequest {
    action: String,
    #[serde(default)]
    volume: Option<i32>,
}

#[derive(Debug, Deserialize)]
struct MaRefreshRequest {
    #[serde(default)]
    force: bool,
}

#[derive(Debug, Deserialize)]
struct MaConnectRequest {
    username: String,
    password: String,
}

async fn handle_media_control(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<MediaControlRequest>, JsonRejection>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }

    let Json(req) = match body {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };

    let action = req.action.trim().to_ascii_lowercase();
    let valid_action = matches!(
        action.as_str(),
        "pause" | "resume" | "stop" | "next" | "previous" | "volume"
    );
    if !valid_action {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "unsupported_action" })),
        )
            .into_response();
    }

    let vol_str = if action == "volume" {
        match req.volume {
            Some(v) if (0..=100).contains(&v) => Some(v.to_string()),
            Some(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": "volume_out_of_range" })),
                )
                    .into_response();
            }
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": "volume_required" })),
                )
                    .into_response();
            }
        }
    } else {
        None
    };

    let Some(mc) = state.media_client.read().await.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "media_client_unavailable" })),
        )
            .into_response();
    };

    if !mc.control(&action, vol_str.as_deref()).await {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": "media_control_failed" })),
        )
            .into_response();
    }

    let now = mc.now_playing().await;
    state.state_store.update_media(|m| {
        if now.connected {
            m.music_assistant_connected = true;
            m.source = now.source;
            m.playback_state = now.state;
            m.track_title = now.title;
            m.artist = now.artist;
            m.volume = now.volume;
        }
    });
    let updated_media = state
        .state_store
        .snapshot(None, None, false)
        .get("media")
        .cloned()
        .unwrap_or_else(|| json!({}));
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({ "ok": true, "media": updated_media })),
    )
        .into_response()
}

async fn handle_ma_refresh(
    State(state): State<ServerAppState>,
    body: Result<Json<MaRefreshRequest>, JsonRejection>,
) -> Response {
    let force = match body {
        Ok(Json(req)) => req.force,
        Err(JsonRejection::MissingJsonContentType(_)) => false,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };

    let Some(mc) = state.media_client.read().await.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "media_client_unavailable" })),
        )
            .into_response();
    };

    match mc.ensure_authenticated(force).await {
        Ok(token) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({ "ok": true, "token": token })),
        )
            .into_response(),
        Err(err) => {
            let msg = err.to_string();
            let code = if msg.contains("login required") || msg.contains("credentials") {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            (code, Json(json!({ "ok": false, "error": msg }))).into_response()
        }
    }
}

async fn handle_ma_connect(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<MaConnectRequest>, JsonRejection>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }

    let Json(req) = match body {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };

    if req.username.trim().is_empty() || req.password.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "credentials_required" })),
        )
            .into_response();
    }

    let Some(mc) = state.media_client.read().await.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "media_client_unavailable" })),
        )
            .into_response();
    };

    match mc.connect_with_credentials(&req.username, &req.password).await {
        Ok(()) => {
            state.state_store.update_media(|m| {
                m.music_assistant_connected = true;
                m.music_assistant_status = "connected".to_string();
            });
            state
                .state_store
                .set_service_health("music-assistant", "ok", "connected");
            let now = mc.now_playing().await;
            if now.connected {
                state.state_store.update_media(|m| {
                    m.source = now.source;
                    m.playback_state = now.state;
                    m.track_title = now.title;
                    m.artist = now.artist;
                    m.volume = now.volume;
                });
            }
            (
                StatusCode::OK,
                [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
                Json(json!({
                    "ok": true,
                    "connected": true,
                    "status": "connected"
                })),
            )
                .into_response()
        }
        Err(err) => {
            let status = match &err {
                crate::media_client::MaConnectError::InvalidInput(_) => StatusCode::BAD_REQUEST,
                crate::media_client::MaConnectError::InvalidCredentials(_) => {
                    StatusCode::UNAUTHORIZED
                }
                crate::media_client::MaConnectError::UpstreamUnavailable(_) => {
                    StatusCode::BAD_GATEWAY
                }
                crate::media_client::MaConnectError::Internal(_) => {
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            };
            (
                status,
                Json(json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
struct DialogueSendRequest {
    text: String,
    #[serde(default)]
    speak: bool,
}

async fn handle_dialogue_send(
    State(state): State<ServerAppState>,
    body: Result<Json<DialogueSendRequest>, JsonRejection>,
) -> Response {
    let Json(req) = match body {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };
    let text = req.text.trim().to_string();
    if text.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "empty_message" })),
        )
            .into_response();
    }
    if text.len() > 8192 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "message_too_long" })),
        )
            .into_response();
    }
    let fsm_opt = state.dialogue_fsm.read().await.clone();
    let Some(fsm) = fsm_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "dialogue_fsm_unavailable" })),
        )
            .into_response();
    };
    let speak = req.speak;
    tokio::spawn(async move {
        if let Err(err) = fsm.handle_text_message(&text, speak).await {
            warn!("handle_text_message failed: {err}");
        }
    });
    Json(json!({ "ok": true })).into_response()
}

async fn handle_dialogue_interrupt(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }
    let fsm_opt = state.dialogue_fsm.read().await.clone();
    let Some(fsm) = fsm_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "dialogue_fsm_unavailable" })),
        )
            .into_response();
    };
    let interrupted = fsm.interrupt_active_turn().await;
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({
            "ok": true,
            "interrupted": interrupted,
        })),
    )
        .into_response()
}

fn serialize_thread_summary(row: &ThreadRow) -> Value {
    let effective_tokens = VoiceThreadLifecycleState::from(row).effective_tokens();
    json!({
        "id": row.id,
        "title": row.title,
        "status": row.status,
        "close_reason": row.close_reason,
        "episode_id": row.episode_id,
        "created_at_ms": row.created_at_ms,
        "last_user_turn_at_ms": row.last_user_turn_at_ms,
        "closed_at_ms": row.closed_at_ms,
        "dialogue_turns": row.dialogue_turns,
        "turns_since_compact": row.turns_since_compact,
        "compaction_count": row.compaction_count,
        "last_compacted_at_ms": row.last_compacted_at_ms,
        "transcript_chars": row.transcript_chars,
        "last_input_tokens": row.last_input_tokens,
        "effective_tokens": effective_tokens,
        "rolling_summary": row.rolling_summary,
    })
}

#[derive(Debug, Default, Deserialize)]
struct ThreadsListQuery {
    limit: Option<i64>,
    offset: Option<i64>,
}

async fn handle_threads_list(
    State(state): State<ServerAppState>,
    Query(q): Query<ThreadsListQuery>,
) -> Response {
    let fsm_opt = state.dialogue_fsm.read().await.clone();
    let Some(fsm) = fsm_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "conversation_db_unavailable" })),
        )
            .into_response();
    };
    let Some(db) = fsm.db() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "conversation_db_unavailable" })),
        )
            .into_response();
    };

    let limit = q.limit.unwrap_or(30).clamp(1, 100) as usize;
    let offset = q.offset.unwrap_or(0).max(0) as usize;

    let mut rows = match db.list_threads(limit + 1, offset).await {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response();
        }
    };
    let has_more = rows.len() > limit;
    if has_more {
        rows.truncate(limit);
    }
    let active_thread_id = fsm.active_thread_row().await.map(|r| r.id);
    let threads: Vec<Value> = rows.iter().map(serialize_thread_summary).collect();

    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({
            "ok": true,
            "active_thread_id": active_thread_id,
            "has_more": has_more,
            "threads": threads,
        })),
    )
        .into_response()
}

#[derive(Debug, Default, Deserialize)]
struct ThreadMessagesQuery {
    before_seq: Option<i64>,
    limit: Option<i64>,
}

async fn handle_thread_messages(
    State(state): State<ServerAppState>,
    AxumPath(thread_id): AxumPath<String>,
    Query(q): Query<ThreadMessagesQuery>,
) -> Response {
    let thread_id = thread_id.trim();
    if thread_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "empty_thread_id" })),
        )
            .into_response();
    }
    if let Some(before) = q.before_seq {
        if before <= 0 {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "invalid_before_seq" })),
            )
                .into_response();
        }
    }

    let fsm_opt = state.dialogue_fsm.read().await.clone();
    let Some(db) = fsm_opt.as_ref().and_then(|f| f.db()) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "conversation_db_unavailable" })),
        )
            .into_response();
    };

    let thread = match db.get_thread(thread_id).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "ok": false, "error": "thread_not_found" })),
            )
                .into_response();
        }
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response();
        }
    };

    let limit = q.limit.unwrap_or(40).clamp(1, 100) as usize;
    let page = match db.list_thread_messages(thread_id, q.before_seq, limit).await {
        Ok(p) => p,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response();
        }
    };
    let next_before_seq = if page.has_more {
        page.messages.first().map(|m| m.message.seq)
    } else {
        None
    };

    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({
            "ok": true,
            "thread": serialize_thread_summary(&thread),
            "messages": page.messages,
            "has_more": page.has_more,
            "next_before_seq": next_before_seq,
        })),
    )
        .into_response()
}

#[derive(Debug, Default, Deserialize)]
struct ThreadSearchQuery {
    q: Option<String>,
    limit: Option<i64>,
}

async fn handle_threads_search(
    State(state): State<ServerAppState>,
    Query(q): Query<ThreadSearchQuery>,
) -> Response {
    let query = q.q.as_deref().map(str::trim).unwrap_or("");
    if query.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "empty_query" })),
        )
            .into_response();
    }

    let fsm_opt = state.dialogue_fsm.read().await.clone();
    let Some(db) = fsm_opt.as_ref().and_then(|f| f.db()) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "conversation_db_unavailable" })),
        )
            .into_response();
    };

    let limit = q.limit.unwrap_or(20).clamp(1, 50) as usize;
    match db.search_messages_fts(query, limit).await {
        Ok(results) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({
                "ok": true,
                "query": query,
                "results": results,
            })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct DialogueResetRequest {
    #[serde(default = "default_true")]
    clear_handoff: bool,
}

async fn handle_dialogue_reset(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
    body: Bytes,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }
    let clear_handoff = if body.is_empty() {
        true
    } else {
        match serde_json::from_slice::<DialogueResetRequest>(&body) {
            Ok(req) => req.clear_handoff,
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
                )
                    .into_response();
            }
        }
    };

    let fsm_opt = state.dialogue_fsm.read().await.clone();
    let Some(fsm) = fsm_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "dialogue_fsm_unavailable" })),
        )
            .into_response();
    };
    if fsm.db().is_none() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "conversation_db_unavailable" })),
        )
            .into_response();
    }

    match fsm
        .reset_dialogue_thread("manual_web_reset", clear_handoff)
        .await
    {
        Ok(created) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({
                "ok": true,
                "thread_id": created.id,
                "episode_id": created.episode_id,
                "created_at_ms": created.created_at_ms,
            })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

fn build_wav_from_pcm16(pcm16: &[u8], sample_rate: u32) -> Vec<u8> {
    let channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let byte_rate: u32 = sample_rate * u32::from(channels) * u32::from(bits_per_sample / 8);
    let block_align: u16 = channels * (bits_per_sample / 8);
    let data_len: u32 = pcm16.len().min(u32::MAX as usize - 36) as u32;
    let riff_size: u32 = 36 + data_len;

    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(&pcm16[..data_len as usize]);
    out
}

async fn decode_browser_audio_to_pcm16(audio_bytes: &[u8]) -> Result<Vec<u8>, String> {
    let tmp_path = std::env::temp_dir().join(format!(
        "engram-web-voice-{}.bin",
        Uuid::new_v4().simple()
    ));
    tokio::fs::write(&tmp_path, audio_bytes)
        .await
        .map_err(|e| format!("temp_write_failed: {e}"))?;

    let output_res = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-i",
            ])
            .arg(&tmp_path)
            .args(["-ac", "1", "-ar", "16000", "-f", "s16le", "pipe:1"])
            .output(),
    )
    .await;

    let _ = tokio::fs::remove_file(&tmp_path).await;

    let output = match output_res {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => return Err(format!("ffmpeg_spawn_failed: {e}")),
        Err(_) => return Err("ffmpeg_timeout".to_string()),
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("ffmpeg_decode_failed: {stderr}"));
    }
    if output.stdout.len() < 320 {
        return Err("audio_too_short".to_string());
    }
    Ok(output.stdout)
}

#[derive(Debug, Deserialize)]
struct DialogueVoiceQuery {
    #[serde(default = "default_reply_audio")]
    reply_audio: bool,
}

fn default_reply_audio() -> bool {
    true
}

async fn handle_dialogue_voice(
    State(state): State<ServerAppState>,
    Query(query): Query<DialogueVoiceQuery>,
    body: Bytes,
) -> Response {
    if body.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "empty_audio" })),
        )
            .into_response();
    }
    let fsm_opt = state.dialogue_fsm.read().await.clone();
    let Some(fsm) = fsm_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "dialogue_fsm_unavailable" })),
        )
            .into_response();
    };

    let pcm16 = match decode_browser_audio_to_pcm16(&body).await {
        Ok(pcm) => pcm,
        Err(err) => {
            warn!("Web voice audio decode failed: {err}");
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
    };

    let user_text = match fsm.transcribe_web_audio(&pcm16, 16000).await {
        Ok(t) => t,
        Err(err) => {
            warn!("Web voice STT failed: {err}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "ok": false, "error": format!("stt_failed: {err}") })),
            )
                .into_response();
        }
    };

    if user_text.trim().is_empty() {
        return Json(json!({
            "ok": false,
            "error": "empty_transcript",
            "user_text": "",
        }))
        .into_response();
    }

    let reply_text = match fsm.handle_web_voice_message(&user_text).await {
        Ok(r) => r,
        Err(err) => {
            warn!("Web voice dialogue turn failed: {err}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "ok": false,
                    "error": err,
                    "user_text": user_text,
                })),
            )
                .into_response();
        }
    };

    let mut audio_url: Option<String> = None;
    let mut tts_error: Option<String> = None;
    if query.reply_audio && !reply_text.trim().is_empty() {
        match fsm.synthesize_web_tts(&reply_text).await {
            Ok(tts) if !tts.pcm16.is_empty() => {
                let wav = build_wav_from_pcm16(&tts.pcm16, tts.sample_rate);
                let clip_id = state.clips.register_web_wav(wav);
                audio_url = Some(format!("/api/dialogue/voice-clip/{clip_id}.wav"));
            }
            Ok(_) => {}
            Err(err) => {
                warn!("Web voice TTS synthesis failed: {err}");
                tts_error = Some(err.to_string());
            }
        }
    }

    Json(json!({
        "ok": true,
        "user_text": user_text,
        "reply_text": reply_text,
        "audio_url": audio_url,
        "tts_error": tts_error,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct DialogueTtsRequest {
    text: String,
}

async fn handle_dialogue_tts(
    State(state): State<ServerAppState>,
    body: Result<Json<DialogueTtsRequest>, JsonRejection>,
) -> Response {
    let Json(req) = match body {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };
    let text = req.text.trim();
    if text.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "empty_text" })),
        )
            .into_response();
    }
    let fsm_opt = state.dialogue_fsm.read().await.clone();
    let Some(fsm) = fsm_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "dialogue_fsm_unavailable" })),
        )
            .into_response();
    };
    match fsm.synthesize_web_tts(text).await {
        Ok(tts) if !tts.pcm16.is_empty() => {
            let wav = build_wav_from_pcm16(&tts.pcm16, tts.sample_rate);
            let clip_id = state.clips.register_web_wav(wav);
            let synth_ms = (tts.latency_ms * 10.0).round() / 10.0;
            let mut resp = Json(json!({
                "ok": true,
                "audio_url": format!("/api/dialogue/voice-clip/{clip_id}.wav"),
                "tts_synth_ms": synth_ms,
            }))
            .into_response();
            if let Ok(val) = axum::http::HeaderValue::from_str(&format!("{synth_ms:.1}")) {
                resp.headers_mut().insert(
                    axum::http::HeaderName::from_static("x-tts-synth-ms"),
                    val,
                );
            }
            resp
        }
        Ok(_) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "ok": false, "error": "empty_tts_audio" })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": format!("tts_failed: {err}") })),
        )
            .into_response(),
    }
}

async fn handle_dialogue_voice_clip(
    State(state): State<ServerAppState>,
    AxumPath(clip_file): AxumPath<String>,
) -> Response {
    let Some(clip_id) = clip_file.strip_suffix(".wav") else {
        return (StatusCode::NOT_FOUND, "Voice clip not found or expired").into_response();
    };
    let Some(wav_bytes) = state.clips.get_web_wav(clip_id) else {
        return (StatusCode::NOT_FOUND, "Voice clip not found or expired").into_response();
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("audio/wav")),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        wav_bytes,
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
struct DialogueVoiceWsQuery {
    token: Option<String>,
}

async fn handle_dialogue_voice_ws(
    State(state): State<ServerAppState>,
    headers: HeaderMap,
    Query(q): Query<DialogueVoiceWsQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if !is_same_origin_ws(&headers) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "ok": false, "error": "origin_forbidden" })),
        )
            .into_response();
    }

    let expected = state.config.server.admin_token.expose().trim().to_string();
    let authorized = is_bearer_authorized(&headers, &expected)
        || q.token
            .as_deref()
            .map(|t| token_matches(&expected, t.trim()))
            .unwrap_or(false);
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))],
            Json(json!({ "ok": false, "error": "unauthorized" })),
        )
            .into_response();
    }

    let fsm_opt = state.dialogue_fsm.read().await.clone();
    let Some(fsm) = fsm_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "dialogue_fsm_unavailable" })),
        )
            .into_response();
    };

    ws.max_message_size(256 * 1024)
        .on_upgrade(move |socket| async move {
            run_dialogue_voice_ws(socket, fsm).await;
        })
}

async fn run_dialogue_voice_ws(socket: AxumWebSocket, fsm: Arc<DialogueFsm>) {
    let (session_id, mut out_rx) = fsm.start_web_live_session().await;
    info!(session_id, "Web live voice WebSocket session started");

    let (mut ws_tx, mut ws_rx) = socket.split();

    let mut send_task = tokio::spawn(async move {
        while let Some(ev) = out_rx.recv().await {
            let msg = match ev {
                WebVoiceOutEvent::State { state } => {
                    AxumWsMessage::Text(json!({ "type": "state", "state": state }).to_string().into())
                }
                WebVoiceOutEvent::AudioStart { sample_rate } => AxumWsMessage::Text(
                    json!({ "type": "audio_start", "sample_rate": sample_rate })
                        .to_string()
                        .into(),
                ),
                WebVoiceOutEvent::AudioChunk(pcm16) => AxumWsMessage::Binary(pcm16.into()),
                WebVoiceOutEvent::AudioEnd => {
                    AxumWsMessage::Text(json!({ "type": "audio_end" }).to_string().into())
                }
                WebVoiceOutEvent::AudioAbort => {
                    AxumWsMessage::Text(json!({ "type": "audio_abort" }).to_string().into())
                }
            };
            if ws_tx.send(msg).await.is_err() {
                break;
            }
        }
        let _ = ws_tx.send(AxumWsMessage::Close(None)).await;
    });

    loop {
        tokio::select! {
            _ = &mut send_task => {
                // Outgoing channel closed (superseded by a newer web live session) or WS write failed.
                break;
            }
            next_msg = ws_rx.next() => {
                match next_msg {
                    Some(Ok(AxumWsMessage::Binary(bytes))) => {
                        if !bytes.is_empty() {
                            fsm.handle_web_audio_frame(session_id, &bytes).await;
                        }
                    }
                    Some(Ok(AxumWsMessage::Text(text))) => {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                            match val.get("type").and_then(|v| v.as_str()) {
                                Some("playback_done") => {
                                    fsm.notify_web_playback_done(session_id).await;
                                }
                                Some("interrupt") => {
                                    fsm.interrupt_web_live_session(session_id).await;
                                }
                                Some("ptt_hold") => {
                                    if let Some(active) = val.get("active").and_then(|v| v.as_bool())
                                    {
                                        fsm.set_web_ptt_held(session_id, active).await;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(AxumWsMessage::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }

    send_task.abort();
    fsm.stop_web_live_session(session_id).await;
    info!(session_id, "Web live voice WebSocket session closed");
}

#[derive(Debug, Deserialize)]
struct DialogueInputRespondRequest {
    answers: HashMap<String, Vec<String>>,
}

async fn handle_dialogue_input_respond(
    State(state): State<ServerAppState>,
    AxumPath(request_id): AxumPath<String>,
    body: Result<Json<DialogueInputRespondRequest>, JsonRejection>,
) -> Response {
    let Json(req) = match body {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };
    let (changed, record_opt, reason) =
        state
            .state_store
            .resolve_user_input_request(&request_id, req.answers, false);
    let Some(record) = record_opt else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "ok": false,
                "error": "not_found",
                "request_id": request_id,
            })),
        )
            .into_response();
    };
    if !changed {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "error": reason,
                "request_id": request_id,
                "status": record.status,
            })),
        )
            .into_response();
    }
    Json(json!({
        "ok": true,
        "request_id": request_id,
        "status": record.status,
        "resolved_at": record.resolved_at,
    }))
    .into_response()
}

async fn handle_approve(
    State(state): State<ServerAppState>,
    AxumPath(approval_id): AxumPath<String>,
) -> Response {
    resolve_approval_http(&state, &approval_id, true)
}

async fn handle_deny(
    State(state): State<ServerAppState>,
    AxumPath(approval_id): AxumPath<String>,
) -> Response {
    resolve_approval_http(&state, &approval_id, false)
}

fn resolve_approval_http(state: &ServerAppState, approval_id: &str, approved: bool) -> Response {
    let (changed, record_opt, reason) =
        state
            .state_store
            .resolve_approval(approval_id, approved, "dashboard", false);
    let Some(record) = record_opt else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "ok": false,
                "error": "not_found",
                "approval_id": approval_id,
            })),
        )
            .into_response();
    };
    if !changed {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "error": reason,
                "approval_id": approval_id,
                "status": record.status,
                "resolved_by": record.resolved_by,
            })),
        )
            .into_response();
    }
    Json(json!({
        "ok": true,
        "approval_id": approval_id,
        "status": record.status,
        "resolved_by": record.resolved_by,
        "resolved_at": record.resolved_at,
    }))
    .into_response()
}

async fn handle_tts_wav(
    State(state): State<ServerAppState>,
    AxumPath(clip_file): AxumPath<String>,
) -> Response {
    let Some(clip_id) = clip_file.strip_suffix(".wav") else {
        return (StatusCode::NOT_FOUND, "TTS clip not found or expired").into_response();
    };
    let Some(served) = state.clips.take_for_serving(clip_id) else {
        return (StatusCode::NOT_FOUND, "TTS clip not found or expired").into_response();
    };

    match served {
        ServedClip::Static(wav_bytes) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("audio/wav")),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            ],
            wav_bytes,
        )
            .into_response(),
        ServedClip::Stream {
            sample_rate,
            mut rx,
            aborted,
            abort_notify,
        } => {
            let ttl = Duration::from_secs_f64(state.config.server.tts_clip_ttl_sec.max(1.0));
            let clips = Arc::clone(&state.clips);
            let cid = clip_id.to_string();

            let (out_tx, out_rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
            tokio::spawn(async move {
                let hdr = Bytes::copy_from_slice(&make_streaming_wav_header(sample_rate, 1, 2));
                if out_tx.send(Ok(hdr)).await.is_err() {
                    clips.delete(&cid);
                    return;
                }
                loop {
                    if aborted.load(Ordering::SeqCst) {
                        break;
                    }
                    let next_chunk = tokio::select! {
                        biased;
                        _ = abort_notify.notified() => None,
                        res = tokio::time::timeout(ttl, rx.recv()) => {
                            match res {
                                Ok(Some(Some(chunk))) => Some(chunk),
                                _ => None,
                            }
                        }
                    };
                    if aborted.load(Ordering::SeqCst) {
                        break;
                    }
                    let Some(chunk) = next_chunk else {
                        break;
                    };
                    if out_tx.send(Ok(chunk)).await.is_err() {
                        break;
                    }
                }
                clips.delete(&cid);
            });

            let stream = tokio_stream::wrappers::ReceiverStream::new(out_rx);
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, HeaderValue::from_static("audio/wav")),
                    (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                ],
                Body::from_stream(stream),
            )
                .into_response()
        }
    }
}

fn validate_cache_file_name(file_name: &str) -> Option<&'static str> {
    if file_name.is_empty()
        || file_name.contains('/')
        || file_name.contains('\\')
        || file_name.contains('\0')
        || file_name.contains("..")
    {
        return None;
    }
    let (stem, ext) = file_name.split_once('.')?;
    if stem.is_empty()
        || !stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    match ext {
        "m4a" => Some("audio/mp4"),
        "mp3" => Some("audio/mpeg"),
        "opus" | "ogg" => Some("audio/ogg"),
        "webm" => Some("audio/webm"),
        "wav" => Some("audio/wav"),
        _ => None,
    }
}

fn parse_single_byte_range(raw: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let spec = raw.trim().strip_prefix("bytes=")?.trim();
    if spec.is_empty() || spec.contains(',') {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    let start_s = start_s.trim();
    let end_s = end_s.trim();
    if start_s.is_empty() {
        // Suffix byte range: bytes=-<suffix>
        let suffix: u64 = end_s.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }
    let start: u64 = start_s.parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if end_s.is_empty() {
        total - 1
    } else {
        let parsed_end: u64 = end_s.parse().ok()?;
        if parsed_end < start {
            return None;
        }
        parsed_end.min(total - 1)
    };
    Some((start, end))
}

async fn handle_media_cache(
    State(state): State<ServerAppState>,
    AxumPath(file_name): AxumPath<String>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Some(content_type) = validate_cache_file_name(&file_name) else {
        return (StatusCode::BAD_REQUEST, "Invalid media cache file name").into_response();
    };

    let path = state.config.media.media_cache_dir.join(&file_name);
    let meta = match tokio::fs::metadata(&path).await {
        Ok(m) if m.is_file() => m,
        _ => return (StatusCode::NOT_FOUND, "Not found").into_response(),
    };
    let total = meta.len();

    let range_header = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(raw_range) = range_header {
        let Some((start, end)) = parse_single_byte_range(raw_range, total) else {
            let content_range = format!("bytes */{total}");
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [
                    (header::ACCEPT_RANGES, HeaderValue::from_static("bytes")),
                    (
                        header::CONTENT_RANGE,
                        HeaderValue::from_str(&content_range)
                            .unwrap_or_else(|_| HeaderValue::from_static("bytes */0")),
                    ),
                ],
                Body::empty(),
            )
                .into_response();
        };

        let len = end - start + 1;
        let content_range = format!("bytes {start}-{end}/{total}");
        let mut resp_headers = HeaderMap::new();
        resp_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        resp_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
        if let Ok(val) = HeaderValue::from_str(&content_range) {
            resp_headers.insert(header::CONTENT_RANGE, val);
        }
        if let Ok(val) = HeaderValue::from_str(&len.to_string()) {
            resp_headers.insert(header::CONTENT_LENGTH, val);
        }

        if method == Method::HEAD {
            return (StatusCode::PARTIAL_CONTENT, resp_headers, Body::empty()).into_response();
        }

        let mut file = match tokio::fs::File::open(&path).await {
            Ok(f) => f,
            Err(_) => return (StatusCode::NOT_FOUND, "Not found").into_response(),
        };
        if file.seek(SeekFrom::Start(start)).await.is_err() {
            return (StatusCode::INTERNAL_SERVER_ERROR, "Seek failed").into_response();
        }
        let limited = file.take(len);
        let stream = ReaderStream::new(limited);
        return (
            StatusCode::PARTIAL_CONTENT,
            resp_headers,
            Body::from_stream(stream),
        )
            .into_response();
    }

    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    resp_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Ok(val) = HeaderValue::from_str(&total.to_string()) {
        resp_headers.insert(header::CONTENT_LENGTH, val);
    }

    if method == Method::HEAD {
        return (StatusCode::OK, resp_headers, Body::empty()).into_response();
    }

    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => return (StatusCode::NOT_FOUND, "Not found").into_response(),
    };
    let stream = ReaderStream::new(file);
    (StatusCode::OK, resp_headers, Body::from_stream(stream)).into_response()
}

// --- Task Management Admin API ---

#[derive(Deserialize)]
struct TaskSpawnBody {
    title: Option<String>,
    prompt: Option<String>,
    cwd: Option<String>,
}

async fn handle_task_spawn(
    State(state): State<ServerAppState>,
    Json(body): Json<TaskSpawnBody>,
) -> Response {
    let mgr_opt = state.task_manager.read().await.clone();
    let Some(mgr) = mgr_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "task_manager_unavailable" })),
        )
            .into_response();
    };
    let title = body.title.unwrap_or_else(|| "Фоновая задача".to_string());
    let prompt = body.prompt.unwrap_or_default();
    let audio_target = match state.dialogue_fsm.read().await.clone() {
        Some(fsm) => fsm.last_user_audio_target().await,
        None => crate::dialogue::fsm::ResponseAudioTarget::Station,
    };
    let res = mgr
        .spawn_with_target(&title, &prompt, body.cwd, audio_target)
        .await;
    Json(res).into_response()
}

#[derive(Deserialize)]
struct TaskListQuery {
    include_completed: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    page: Option<usize>,
    demo: Option<String>,
}

async fn handle_task_list(
    State(state): State<ServerAppState>,
    Query(q): Query<TaskListQuery>,
) -> Response {
    let include = q
        .include_completed
        .as_deref()
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    let paginated = q.limit.is_some() || q.offset.is_some() || q.page.is_some();

    if is_demo_param(q.demo.as_deref(), state.config.server.demo_mode) {
        let all = state.state_store.demo_tasks_list(include);
        let total = all.len();
        if paginated {
            let limit = q.limit.unwrap_or(20).clamp(1, 100);
            let offset = q
                .offset
                .unwrap_or_else(|| q.page.unwrap_or(1).saturating_sub(1).saturating_mul(limit));
            let tasks: Vec<_> = all.into_iter().skip(offset).take(limit).collect();
            let has_more = offset.saturating_add(tasks.len()) < total;
            return Json(json!({
                "ok": true,
                "tasks": tasks,
                "total": total,
                "limit": limit,
                "offset": offset,
                "has_more": has_more,
            }))
            .into_response();
        }
        return Json(json!({
            "ok": true,
            "tasks": all,
            "total": total,
            "limit": total,
            "offset": 0,
            "has_more": false,
        }))
        .into_response();
    }

    let mgr_opt = state.task_manager.read().await.clone();
    let Some(mgr) = mgr_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "task_manager_unavailable" })),
        )
            .into_response();
    };
    if paginated {
        let limit = q.limit.unwrap_or(20).clamp(1, 100);
        let offset = q
            .offset
            .unwrap_or_else(|| q.page.unwrap_or(1).saturating_sub(1).saturating_mul(limit));
        let page = mgr.list_tasks_page(include, limit, offset).await;
        return Json(json!({
            "ok": true,
            "tasks": page.tasks,
            "total": page.total,
            "limit": page.limit,
            "offset": page.offset,
            "has_more": page.has_more,
        }))
        .into_response();
    }
    let tasks = mgr.list_tasks(include);
    let total = tasks.len();
    Json(json!({
        "ok": true,
        "tasks": tasks,
        "total": total,
        "limit": total,
        "offset": 0,
        "has_more": false,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct T3WatchRegisterBody {
    thread_id: String,
    run_id: Option<String>,
    subject: Option<String>,
}

async fn handle_t3_watch_register(
    State(state): State<ServerAppState>,
    Json(body): Json<T3WatchRegisterBody>,
) -> Response {
    let mgr_opt = state.t3_watch.read().await.clone();
    let Some(mgr) = mgr_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "t3_watch_unavailable" })),
        )
            .into_response();
    };
    let subject = body.subject.unwrap_or_else(|| "Задача в T3 Code".to_string());
    let audio_target = match state.dialogue_fsm.read().await.clone() {
        Some(fsm) => fsm.last_user_audio_target().await,
        None => crate::dialogue::fsm::ResponseAudioTarget::Station,
    };
    let watch_id = mgr.register_with_target(body.thread_id, body.run_id, subject, audio_target);
    Json(json!({ "ok": true, "watch_id": watch_id })).into_response()
}

async fn handle_t3_watch_list(State(state): State<ServerAppState>) -> Response {
    let mgr_opt = state.t3_watch.read().await.clone();
    let Some(mgr) = mgr_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "t3_watch_unavailable" })),
        )
            .into_response();
    };
    let watches = mgr.list();
    Json(json!({ "ok": true, "watches": watches })).into_response()
}

async fn handle_task_status(
    State(state): State<ServerAppState>,
    AxumPath(task_id): AxumPath<String>,
) -> Response {
    let mgr_opt = state.task_manager.read().await.clone();
    let Some(mgr) = mgr_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "task_manager_unavailable" })),
        )
            .into_response();
    };
    let res = mgr.get_status(&task_id).await;
    let ok = res["ok"].as_bool().unwrap_or(false);
    let status = if ok {
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    };
    (status, Json(res)).into_response()
}

#[derive(Deserialize)]
struct TaskSteerBody {
    instruction: Option<String>,
}

async fn handle_task_steer(
    State(state): State<ServerAppState>,
    AxumPath(task_id): AxumPath<String>,
    Json(body): Json<TaskSteerBody>,
) -> Response {
    let mgr_opt = state.task_manager.read().await.clone();
    let Some(mgr) = mgr_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "task_manager_unavailable" })),
        )
            .into_response();
    };
    let res = mgr
        .steer(&task_id, body.instruction.as_deref().unwrap_or(""))
        .await;
    let ok = res["ok"].as_bool().unwrap_or(false);
    let status = if ok {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    (status, Json(res)).into_response()
}

async fn handle_task_cancel(
    State(state): State<ServerAppState>,
    AxumPath(task_id): AxumPath<String>,
) -> Response {
    let mgr_opt = state.task_manager.read().await.clone();
    let Some(mgr) = mgr_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "task_manager_unavailable" })),
        )
            .into_response();
    };
    let res = mgr.cancel(&task_id).await;
    let ok = res["ok"].as_bool().unwrap_or(false);
    let status = if ok {
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    };
    (status, Json(res)).into_response()
}

#[derive(Debug, Deserialize)]
struct NotifySendPayload {
    title: Option<String>,
    body: String,
    level: Option<String>,
    group: Option<String>,
    url: Option<String>,
    copy: Option<String>,
    sound: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NotifySettingsPayload {
    device_key: String,
}

async fn handle_notify_settings(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<NotifySettingsPayload>, JsonRejection>,
) -> Response {
    if browser_credentials_demo(&state, q.demo.as_deref()) {
        return browser_credentials_demo_conflict();
    }
    let Ok(Json(payload)) = body else {
        return browser_credentials_bad_request("invalid_json");
    };
    let key = payload.device_key.trim().to_string();
    if key.len() > 256 || key.chars().any(|c| c.is_control()) {
        return browser_credentials_bad_request("invalid_device_key");
    }
    let notifier_opt = state.phone_notifier.read().await.clone();
    let Some(notifier) = notifier_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({ "ok": false, "error": "phone_notifier_unavailable" })),
        )
            .into_response();
    };
    if let Err(err) = notifier.update_device_key(key) {
        warn!("Failed to update Bark device key: {err}");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({ "ok": false, "error": "persist_failed" })),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({
            "ok": true,
            "configured": notifier.is_configured(),
            "provider": notifier.provider_name(),
        })),
    )
        .into_response()
}

async fn handle_notify_status(State(state): State<ServerAppState>) -> Response {
    let notifier_opt = state.phone_notifier.read().await.clone();
    let Some(notifier) = notifier_opt else {
        return (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "configured": false,
                "provider": "none",
                "proxy_path": "/bark",
                "public_hosts": state.config.bark.public_hosts,
            })),
        )
            .into_response();
    };
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "configured": notifier.is_configured(),
            "provider": notifier.provider_name(),
            "server_url": notifier.server_url(),
            "proxy_path": "/bark",
            "public_hosts": state.config.bark.public_hosts,
            "default_group": notifier.default_group(),
            "notify_background_tasks": notifier.notify_background_tasks(),
        })),
    )
        .into_response()
}

async fn resolve_calendar_db(state: &ServerAppState) -> Option<Arc<ConversationDb>> {
    if let Some(db) = state.conversation_db.read().await.clone() {
        return Some(db);
    }
    state
        .dialogue_fsm
        .read()
        .await
        .as_ref()
        .and_then(|fsm| fsm.db())
}

fn calendar_db_unavailable_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({ "ok": false, "error": "calendar_db_unavailable" })),
    )
        .into_response()
}

fn calendar_error_response(err: CalendarDbError) -> Response {
    match err {
        CalendarDbError::InvalidInput(msg) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": msg })),
        )
            .into_response(),
        CalendarDbError::NotFound => (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "calendar_event_not_found" })),
        )
            .into_response(),
        CalendarDbError::Storage(e) => {
            warn!("Calendar storage error: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": "calendar_storage_error" })),
            )
                .into_response()
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct CalendarListQuery {
    from: Option<String>,
    to: Option<String>,
    query: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CalendarCreateBody {
    title: String,
    #[serde(default)]
    description: Option<String>,
    start_at: String,
    #[serde(default)]
    end_at: Option<String>,
    #[serde(default)]
    all_day: bool,
    #[serde(default)]
    rrule: Option<String>,
    #[serde(default)]
    location: Option<String>,
    #[serde(default)]
    color: Option<String>,
    #[serde(default, alias = "source")]
    created_by: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    task_prompt: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
}

fn deserialize_patch_opt<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(deserializer)?))
}

#[derive(Debug, Default, Deserialize)]
struct CalendarUpdateBody {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    start_at: Option<String>,
    #[serde(default, deserialize_with = "deserialize_patch_opt")]
    end_at: Option<Option<String>>,
    #[serde(default)]
    all_day: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_patch_opt")]
    rrule: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch_opt")]
    location: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch_opt")]
    color: Option<Option<String>>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default, deserialize_with = "deserialize_patch_opt")]
    task_prompt: Option<Option<String>>,
    #[serde(default)]
    enabled: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct CalendarFeedQuery {
    token: Option<String>,
}

fn calendar_ics_response(body: String, disposition: &'static str) -> Response {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/calendar; charset=utf-8"),
            ),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static(disposition),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-cache, no-store, must-revalidate"),
            ),
        ],
        body,
    )
        .into_response()
}

fn calendar_subscription_response(token: String) -> Response {
    let feed_path = format!("/api/calendar/feed.ics?token={token}");
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({
            "ok": true,
            "ics_token": token,
            "feed_path": feed_path,
            "export_path": "/api/calendar/export.ics",
        })),
    )
        .into_response()
}

async fn handle_calendar_list(
    State(state): State<ServerAppState>,
    Query(q): Query<CalendarListQuery>,
) -> Response {
    let Some(db) = resolve_calendar_db(&state).await else {
        return calendar_db_unavailable_response();
    };
    match db
        .list_calendar_events(q.from.as_deref(), q.to.as_deref(), q.query.as_deref())
        .await
    {
        Ok(events) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "events": events })),
        )
            .into_response(),
        Err(err) => calendar_error_response(err),
    }
}

async fn handle_calendar_get(
    State(state): State<ServerAppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let Some(db) = resolve_calendar_db(&state).await else {
        return calendar_db_unavailable_response();
    };
    match db.get_calendar_event(&id).await {
        Ok(Some(event)) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "event": event })),
        )
            .into_response(),
        Ok(None) => calendar_error_response(CalendarDbError::NotFound),
        Err(err) => calendar_error_response(err),
    }
}

async fn handle_calendar_create(
    State(state): State<ServerAppState>,
    payload: Result<Json<CalendarCreateBody>, JsonRejection>,
) -> Response {
    let Json(body) = match payload {
        Ok(p) => p,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };
    let Some(db) = resolve_calendar_db(&state).await else {
        return calendar_db_unavailable_response();
    };
    let input = NewCalendarEvent {
        title: body.title,
        description: body.description.unwrap_or_default(),
        start_at: body.start_at,
        end_at: body.end_at,
        all_day: body.all_day,
        rrule: body.rrule,
        location: body.location,
        color: body.color,
        created_by: body.created_by.unwrap_or_else(|| "user".to_string()),
        kind: body
            .kind
            .unwrap_or_else(|| crate::db::CALENDAR_KIND_EVENT.to_string()),
        task_prompt: body.task_prompt,
        enabled: body.enabled.unwrap_or(true),
    };
    match db.create_calendar_event(input).await {
        Ok(event) => (
            StatusCode::CREATED,
            Json(json!({ "ok": true, "event": event })),
        )
            .into_response(),
        Err(err) => calendar_error_response(err),
    }
}

async fn handle_calendar_update(
    State(state): State<ServerAppState>,
    AxumPath(id): AxumPath<String>,
    payload: Result<Json<CalendarUpdateBody>, JsonRejection>,
) -> Response {
    let Json(body) = match payload {
        Ok(p) => p,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };
    let Some(db) = resolve_calendar_db(&state).await else {
        return calendar_db_unavailable_response();
    };
    let patch = UpdateCalendarEvent {
        title: body.title,
        description: body.description,
        start_at: body.start_at,
        end_at: body.end_at,
        all_day: body.all_day,
        rrule: body.rrule,
        location: body.location,
        color: body.color,
        kind: body.kind,
        task_prompt: body.task_prompt,
        enabled: body.enabled,
    };
    match db.update_calendar_event(&id, patch).await {
        Ok(event) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "event": event })),
        )
            .into_response(),
        Err(err) => calendar_error_response(err),
    }
}

async fn handle_calendar_delete(
    State(state): State<ServerAppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let Some(db) = resolve_calendar_db(&state).await else {
        return calendar_db_unavailable_response();
    };
    match db.delete_calendar_event(&id).await {
        Ok(true) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "deleted": true, "id": id })),
        )
            .into_response(),
        Ok(false) => calendar_error_response(CalendarDbError::NotFound),
        Err(err) => calendar_error_response(err),
    }
}

async fn handle_calendar_run(
    State(state): State<ServerAppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let Some(db) = resolve_calendar_db(&state).await else {
        return calendar_db_unavailable_response();
    };
    let Some(task_manager) = state.task_manager.read().await.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "task_manager_unavailable" })),
        )
            .into_response();
    };
    match crate::calendar_scheduler::trigger_calendar_ai_task_now(&db, &task_manager, &id).await {
        Ok(outcome) => {
            if outcome.status == "triggered" {
                (
                    StatusCode::OK,
                    Json(json!({
                        "ok": true,
                        "task_id": outcome.task_id,
                        "status": outcome.status,
                        "event": outcome.event,
                    })),
                )
                    .into_response()
            } else {
                let code = if outcome.status == "skipped_busy" {
                    StatusCode::TOO_MANY_REQUESTS
                } else {
                    StatusCode::BAD_GATEWAY
                };
                (
                    code,
                    Json(json!({
                        "ok": false,
                        "status": outcome.status,
                        "error": outcome.error.unwrap_or_else(|| "task_spawn_failed".to_string()),
                        "message": outcome.message,
                        "event": outcome.event,
                    })),
                )
                    .into_response()
            }
        }
        Err(err) => calendar_error_response(err),
    }
}

async fn handle_calendar_subscription_get(State(state): State<ServerAppState>) -> Response {
    let Some(db) = resolve_calendar_db(&state).await else {
        return calendar_db_unavailable_response();
    };
    match db.get_or_create_calendar_ics_token().await {
        Ok(token) => calendar_subscription_response(token),
        Err(err) => {
            warn!("Failed to read/create calendar ICS token: {err}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": "calendar_token_error" })),
            )
                .into_response()
        }
    }
}

async fn handle_calendar_subscription_rotate(State(state): State<ServerAppState>) -> Response {
    let Some(db) = resolve_calendar_db(&state).await else {
        return calendar_db_unavailable_response();
    };
    match db.rotate_calendar_ics_token().await {
        Ok(token) => calendar_subscription_response(token),
        Err(err) => {
            warn!("Failed to rotate calendar ICS token: {err}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": "calendar_token_error" })),
            )
                .into_response()
        }
    }
}

async fn handle_calendar_export_ics(State(state): State<ServerAppState>) -> Response {
    let Some(db) = resolve_calendar_db(&state).await else {
        return calendar_db_unavailable_response();
    };
    match db.list_calendar_events(None, None, None).await {
        Ok(events) => calendar_ics_response(
            render_ics_calendar(&events, "ENGRAM"),
            "attachment; filename=\"engram-calendar.ics\"",
        ),
        Err(err) => calendar_error_response(err),
    }
}

async fn handle_calendar_feed_ics(
    State(state): State<ServerAppState>,
    Query(q): Query<CalendarFeedQuery>,
) -> Response {
    let Some(db) = resolve_calendar_db(&state).await else {
        return calendar_db_unavailable_response();
    };
    let provided = q.token.as_deref().map(str::trim).unwrap_or("");
    let stored = match db.get_calendar_ics_token().await {
        Ok(tok) => tok,
        Err(err) => {
            warn!("Failed to read calendar ICS token for feed request: {err}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": "calendar_token_error" })),
            )
                .into_response();
        }
    };
    let authorized = stored
        .as_deref()
        .is_some_and(|expected| token_matches(expected, provided));
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({ "ok": false, "error": "unauthorized" })),
        )
            .into_response();
    }
    match db.list_calendar_events(None, None, None).await {
        Ok(events) => calendar_ics_response(
            render_ics_calendar(&events, "ENGRAM"),
            "inline; filename=\"engram-calendar.ics\"",
        ),
        Err(err) => calendar_error_response(err),
    }
}

const BARK_PROXY_LOOP_HEADER: &str = "x-engram-bark-proxy";
const BARK_PROXY_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

fn is_hop_by_hop_header(name: &axum::http::HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
    )
}

fn collect_connection_headers(headers: &HeaderMap) -> Vec<String> {
    let mut extra = Vec::new();
    for val in headers.get_all(header::CONNECTION) {
        if let Ok(s) = val.to_str() {
            for token in s.split(',') {
                let clean = token.trim().to_ascii_lowercase();
                if !clean.is_empty() {
                    extra.push(clean);
                }
            }
        }
    }
    extra
}

async fn bark_host_routing_middleware(
    State(state): State<ServerAppState>,
    req: Request,
    next: Next,
) -> Response {
    if !state.config.bark.public_hosts.is_empty() {
        let host_matches = req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .map(|h| state.config.bark.matches_public_host(h))
            .unwrap_or(false);
        if host_matches {
            let upstream_path = req.uri().path().to_string();
            return proxy_request_to_bark(&state, req, &upstream_path).await;
        }
    }
    next.run(req).await
}

async fn handle_bark_proxy(State(state): State<ServerAppState>, req: Request) -> Response {
    let raw_path = req.uri().path();
    let stripped = raw_path.strip_prefix("/bark").unwrap_or(raw_path);
    let upstream_path = if stripped.is_empty() {
        "/".to_string()
    } else if stripped.starts_with('/') {
        stripped.to_string()
    } else {
        format!("/{stripped}")
    };
    proxy_request_to_bark(&state, req, &upstream_path).await
}

async fn proxy_request_to_bark(
    state: &ServerAppState,
    req: Request,
    upstream_path: &str,
) -> Response {
    if req.headers().contains_key(BARK_PROXY_LOOP_HEADER) {
        return (
            StatusCode::LOOP_DETECTED,
            Json(json!({ "code": 508, "message": "bark_proxy_loop_detected" })),
        )
            .into_response();
    }

    let base = state.config.bark.server_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "code": 503, "message": "bark_server_not_configured" })),
        )
            .into_response();
    }

    let mut target_url = format!("{base}{upstream_path}");
    if let Some(query) = req.uri().query() {
        if !query.is_empty() {
            target_url.push('?');
            target_url.push_str(query);
        }
    }

    let (parts, body) = req.into_parts();
    let req_bytes = match axum::body::to_bytes(body, BARK_PROXY_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({ "code": 413, "message": format!("request_body_too_large: {err}") })),
            )
                .into_response();
        }
    };

    let reqwest_method = match reqwest::Method::from_bytes(parts.method.as_str().as_bytes()) {
        Ok(m) => m,
        Err(_) => {
            return (
                StatusCode::METHOD_NOT_ALLOWED,
                Json(json!({ "code": 405, "message": "unsupported_method" })),
            )
                .into_response();
        }
    };

    let conn_headers = collect_connection_headers(&parts.headers);
    let mut upstream_req = state
        .bark_proxy_client
        .request(reqwest_method, &target_url)
        .header(BARK_PROXY_LOOP_HEADER, "1");

    for (name, value) in &parts.headers {
        let lower = name.as_str();
        if lower == "host"
            || lower == "content-length"
            || is_hop_by_hop_header(name)
            || conn_headers.iter().any(|c| c == lower)
        {
            continue;
        }
        upstream_req = upstream_req.header(name.as_str(), value.as_bytes());
    }

    if let Some(orig_host) = parts.headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
        if !parts.headers.contains_key("x-forwarded-host") {
            upstream_req = upstream_req.header("x-forwarded-host", orig_host);
        }
    }
    if !parts.headers.contains_key("x-forwarded-proto") {
        upstream_req = upstream_req.header("x-forwarded-proto", "http");
    }

    if !req_bytes.is_empty() {
        upstream_req = upstream_req.body(req_bytes);
    }

    let upstream_resp = match upstream_req.send().await {
        Ok(resp) => resp,
        Err(err) => {
            warn!("Bark reverse proxy upstream error ({target_url}): {err}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "code": 502,
                    "message": format!("bark_upstream_unreachable: {err}")
                })),
            )
                .into_response();
        }
    };

    let status = StatusCode::from_u16(upstream_resp.status().as_u16())
        .unwrap_or(StatusCode::BAD_GATEWAY);
    let resp_headers = upstream_resp.headers().clone();
    let resp_conn_headers = collect_connection_headers(&resp_headers);
    let resp_bytes = match upstream_resp.bytes().await {
        Ok(b) => b,
        Err(err) => {
            warn!("Bark reverse proxy response read error ({target_url}): {err}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "code": 502,
                    "message": format!("bark_upstream_read_error: {err}")
                })),
            )
                .into_response();
        }
    };

    let mut builder = Response::builder().status(status);
    for (name, value) in &resp_headers {
        let lower = name.as_str();
        if lower == "content-length"
            || is_hop_by_hop_header(name)
            || resp_conn_headers.iter().any(|c| c == lower)
        {
            continue;
        }
        builder = builder.header(name, value);
    }

    builder
        .body(Body::from(resp_bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn handle_notify_send(
    State(state): State<ServerAppState>,
    Json(payload): Json<NotifySendPayload>,
) -> Response {
    let notifier_opt = state.phone_notifier.read().await.clone();
    let Some(notifier) = notifier_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "phone_notifier_unavailable" })),
        )
            .into_response();
    };
    if !notifier.is_configured() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "ok": false,
                "error": "phone_notifier_not_configured",
                "hint": "Set notifications.bark.device_key (and optional server_url) in engram.yaml"
            })),
        )
            .into_response();
    }
    if payload.body.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "body_required" })),
        )
            .into_response();
    }
    let level = match payload.level.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            match crate::notify::NotificationLevel::parse(raw) {
                Some(l) => l,
                None => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "ok": false,
                            "error": format!("invalid_level: {raw}"),
                            "allowed": ["active", "time_sensitive", "passive", "critical"]
                        })),
                    )
                        .into_response();
                }
            }
        }
        _ => crate::notify::NotificationLevel::Active,
    };

    let notification = crate::notify::PhoneNotification {
        title: payload.title,
        body: payload.body,
        level,
        group: payload.group,
        url: payload.url,
        copy: payload.copy,
        sound: payload.sound,
    };

    match notifier.send(&notification).await {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "provider": notifier.provider_name(),
            })),
        )
            .into_response(),
        Err(err) => {
            warn!("Phone notification send failed: {err}");
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "ok": false,
                    "error": err.to_string(),
                })),
            )
                .into_response()
        }
    }
}

fn room_correction_error_response(err: RoomCorrectionError) -> Response {
    let status = match &err {
        RoomCorrectionError::Unconfigured => StatusCode::SERVICE_UNAVAILABLE,
        RoomCorrectionError::Conflict(_) => StatusCode::CONFLICT,
        RoomCorrectionError::NotCalibrated(_) | RoomCorrectionError::InvalidArgument(_) => {
            StatusCode::BAD_REQUEST
        }
        RoomCorrectionError::Timeout(_) => StatusCode::GATEWAY_TIMEOUT,
        RoomCorrectionError::Upstream(_) => StatusCode::BAD_GATEWAY,
    };
    (
        status,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({ "ok": false, "error": err.to_string() })),
    )
        .into_response()
}

async fn handle_room_correction_status(State(state): State<ServerAppState>) -> Response {
    let status = state.room_correction.get_status().await;
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(status),
    )
        .into_response()
}

async fn handle_room_correction_toggle(
    State(state): State<ServerAppState>,
    payload: Result<Json<ToggleRoomCorrectionRequest>, JsonRejection>,
) -> Response {
    let Json(req) = match payload {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid JSON: {e}") })),
            )
                .into_response();
        }
    };
    match state.room_correction.toggle(req.enabled).await {
        Ok(st) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(st),
        )
            .into_response(),
        Err(e) => room_correction_error_response(e),
    }
}

async fn handle_room_correction_calibrate(State(state): State<ServerAppState>) -> Response {
    match state.room_correction.calibrate().await {
        Ok(st) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(st),
        )
            .into_response(),
        Err(e) => room_correction_error_response(e),
    }
}

async fn handle_loudness_leveling(
    State(state): State<ServerAppState>,
    payload: Result<Json<SetLoudnessLevelingRequest>, JsonRejection>,
) -> Response {
    let Json(req) = match payload {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid JSON: {e}") })),
            )
                .into_response();
        }
    };
    match state.room_correction.set_leveling(req.leveling).await {
        Ok(st) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(st),
        )
            .into_response(),
        Err(e) => room_correction_error_response(e),
    }
}

// --- OpenCode Status Admin API ---

fn merge_ok(ok: bool, snap: Value) -> Value {
    let mut obj = match snap {
        Value::Object(m) => m,
        _ => serde_json::Map::new(),
    };
    obj.insert("ok".to_string(), Value::Bool(ok));
    Value::Object(obj)
}

async fn handle_opencode_status(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
) -> Response {
    let snap = state.state_store.snapshot(
        q.demo.as_deref(),
        Some(public_config_value(&state)),
        !state.config.server.admin_token.is_empty(),
    );
    let body = merge_ok(true, snap["opencode"].clone());
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(body),
    )
        .into_response()
}

#[derive(Deserialize)]
struct OpenCodeSettingsRequest {
    tool_progress_feedback_sec: f64,
}

async fn handle_opencode_settings_get(State(state): State<ServerAppState>) -> Response {
    let settings = if let Some(oc) = state.opencode_client.read().await.clone() {
        OpenCodeRuntimeSettings {
            tool_progress_feedback_sec: oc.tool_progress_feedback_sec(),
        }
    } else {
        *state.opencode_settings.read().await
    };
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({ "ok": true, "settings": settings })),
    )
        .into_response()
}

async fn handle_opencode_settings_post(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<OpenCodeSettingsRequest>, JsonRejection>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }
    let Json(req) = match body {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };
    let settings = OpenCodeRuntimeSettings {
        tool_progress_feedback_sec: req.tool_progress_feedback_sec,
    };
    if let Err(err) = settings.validate() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": err })),
        )
            .into_response();
    }
    if let Err(err) = save_opencode_settings(&state.config.opencode.settings_file, &settings) {
        warn!(
            "Failed to persist opencode settings to {}: {err}",
            state.config.opencode.settings_file.display()
        );
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": format!("persist_failed: {err}") })),
        )
            .into_response();
    }
    *state.opencode_settings.write().await = settings;
    if let Some(oc) = state.opencode_client.read().await.clone() {
        oc.set_tool_progress_feedback_sec(settings.tool_progress_feedback_sec);
    }
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({ "ok": true, "settings": settings })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct OpenCodeCredentialsRequest {
    opencode_api_key: Option<String>,
    alibaba_api_key: Option<String>,
    workspace_id: Option<String>,
}

fn has_control_chars(s: &str) -> bool {
    s.chars().any(|c| c.is_control())
}

async fn handle_opencode_credentials(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<OpenCodeCredentialsRequest>, JsonRejection>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }
    let Json(req) = match body {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };

    if req.opencode_api_key.is_none() && req.alibaba_api_key.is_none() && req.workspace_id.is_none()
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "no_fields_to_update" })),
        )
            .into_response();
    }

    let opencode_api_key = req.opencode_api_key.map(|v| v.trim().to_string());
    let alibaba_api_key = req.alibaba_api_key.map(|v| v.trim().to_string());
    let workspace_id = req.workspace_id.map(|v| v.trim().to_string());

    if opencode_api_key.as_deref().is_some_and(has_control_chars)
        || alibaba_api_key.as_deref().is_some_and(has_control_chars)
        || workspace_id.as_deref().is_some_and(has_control_chars)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "invalid_credential_characters" })),
        )
            .into_response();
    }

    let yaml_path = match state.yaml_config_path.read().await.clone() {
        Some(p) => p,
        None => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": "yaml_config_path_not_configured" })),
            )
                .into_response();
        }
    };

    let patch = crate::yaml_config::YamlCredentialsPatch {
        opencode_api_key: opencode_api_key.clone(),
        alibaba_api_key: alibaba_api_key.clone(),
        workspace_id: workspace_id.clone(),
    };

    {
        let _guard = state.yaml_write_lock.lock().await;
        if let Err(err) = crate::yaml_config::update_yaml_credentials(&yaml_path, &patch) {
            warn!(
                "Failed to persist credentials to {}: {err}",
                yaml_path.display()
            );
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": format!("yaml_write_failed: {err}") })),
            )
                .into_response();
        }
    }

    let (prev_oc_set, prev_ali_set, prev_ws, _) = state.state_store.opencode_credentials_status();
    let new_oc_set = opencode_api_key
        .as_ref()
        .map(|k| !k.is_empty())
        .unwrap_or(prev_oc_set);
    let new_ali_set = alibaba_api_key
        .as_ref()
        .map(|k| !k.is_empty())
        .unwrap_or(prev_ali_set);
    let new_ws = workspace_id.clone().unwrap_or(prev_ws);

    state
        .state_store
        .set_opencode_credentials_status(new_oc_set, new_ali_set, new_ws.clone());

    let fsm = state.dialogue_fsm.read().await.clone();
    if let Some(ref f) = fsm {
        if let Some(ref key) = alibaba_api_key {
            let coerced_to_local = f.set_realtime_api_key(key.clone()).await;
            if coerced_to_local {
                if let Err(err) = save_voice_settings(
                    &state.config.voice.voice_settings_file,
                    &VoiceSettings {
                        pipeline_mode: VoicePipelineMode::Local,
                    },
                ) {
                    warn!(
                        "Failed to persist coerced local voice mode to {}: {err}",
                        state.config.voice.voice_settings_file.display()
                    );
                }
            }
        } else if workspace_id.is_some() {
            f.shutdown_realtime(None).await;
        }
    }

    let opencode = match state.opencode_client.read().await.clone() {
        Some(c) => Some(c),
        None => fsm.as_ref().map(|f| Arc::clone(f.opencode_client())),
    };

    if opencode_api_key.is_some() || workspace_id.is_some() {
        if let Some(ref oc) = opencode {
            oc.update_credentials(opencode_api_key.clone(), workspace_id.clone());
            if workspace_id.is_some() {
                let eff_cfg = oc.effective_config();
                let env_map = state.render_env_map.read().await.clone();
                let out = eff_cfg.config_json_path();
                if let Err(err) = render_opencode_config_json(&eff_cfg, &out, &env_map) {
                    warn!(
                        "Failed to re-render {} after workspace update: {err}",
                        out.display()
                    );
                }
            }
            let _reload_guard = state.skills_manager.reload_lock().lock().await;
            if let Err(err) = oc.reconnect().await {
                warn!("OpenCode reconnect after credential update failed: {err}");
                state.state_store.set_opencode_authenticated(new_oc_set);
            }
        } else if opencode_api_key.is_some() {
            state.state_store.set_opencode_authenticated(new_oc_set);
        }
    }

    let (oc_set, ali_set, ws_id, status) = state.state_store.opencode_credentials_status();
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({
            "ok": true,
            "opencode_api_key_set": oc_set,
            "alibaba_api_key_set": ali_set,
            "workspace_id": ws_id,
            "status": status,
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
struct BrowserSelectRequest {
    engine: String,
}

const MAX_BROWSER_CLIPBOARD_BYTES: usize = 262_144;

#[derive(Debug, Deserialize)]
struct BrowserClipboardPostRequest {
    text: String,
}

#[derive(Debug, Deserialize)]
struct VncWsQuery {
    token: Option<String>,
}

fn bridge_base_url(state: &ServerAppState) -> String {
    state
        .config
        .media
        .browser_bridge_url
        .trim_end_matches('/')
        .to_string()
}

fn bridge_vnc_ws_url(bridge_url: &str) -> String {
    let base = bridge_url.trim_end_matches('/');
    if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}/vnc/ws")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}/vnc/ws")
    } else {
        format!("ws://{base}/vnc/ws")
    }
}

fn sanitize_vnc_subpath(raw: &str) -> Option<String> {
    let trimmed = raw.trim_start_matches('/');
    if trimmed.contains('\0') || trimmed.contains('\\') {
        return None;
    }
    if trimmed.is_empty() {
        return Some("vnc.html".to_string());
    }
    for seg in trimmed.split('/') {
        if seg == ".." {
            return None;
        }
    }
    Some(trimmed.to_string())
}

async fn run_cli_best_effort(
    bin: &str,
    args: &[&str],
    workdir: &Path,
    socket_dir: Option<&Path>,
    timeout_dur: Duration,
) -> bool {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if workdir.is_dir() {
        cmd.current_dir(workdir);
    }
    if let Some(dir) = socket_dir {
        cmd.env("AGENT_BROWSER_SOCKET_DIR", dir);
    }
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    match tokio::time::timeout(timeout_dur, child.wait()).await {
        Ok(Ok(status)) => status.success(),
        _ => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            false
        }
    }
}

async fn resolve_agent_browser_socket_dir(state: &ServerAppState) -> PathBuf {
    let env_map = state.render_env_map.read().await;
    env_map
        .get("AGENT_BROWSER_SOCKET_DIR")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state.config.opencode.agent_browser_socket_dir())
}

async fn reset_agent_browser_sessions(workdir: &Path, socket_dir: &Path) {
    reset_agent_browser_sessions_with_bin("agent-browser", workdir, socket_dir).await;
}

async fn reset_agent_browser_sessions_with_bin(bin: &str, workdir: &Path, socket_dir: &Path) {
    let closed_ok = run_cli_best_effort(
        bin,
        &["close", "--all"],
        workdir,
        Some(socket_dir),
        Duration::from_secs(3),
    )
    .await;

    if let Ok(entries) = std::fs::read_dir(socket_dir) {
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() || ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            let ext = path.extension().and_then(|e| e.to_str());
            let should_remove = matches!(ext, Some("target"))
                || (!closed_ok && matches!(ext, Some("sock" | "pid" | "stream")));
            if should_remove {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn is_same_origin_ws(headers: &HeaderMap) -> bool {
    let Some(origin_val) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Ok(origin_str) = origin_val.to_str() else {
        return false;
    };
    let origin_trimmed = origin_str.trim();
    if origin_trimmed.is_empty() || origin_trimmed.eq_ignore_ascii_case("null") {
        return false;
    }
    let Ok(origin_url) = url::Url::parse(origin_trimmed) else {
        return false;
    };
    if !matches!(origin_url.scheme(), "http" | "https") || origin_url.host_str().is_none() {
        return false;
    }
    let Some(host_str) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let host_trimmed = host_str.trim();
    if host_trimmed.is_empty() {
        return false;
    }
    let Ok(host_url) = url::Url::parse(&format!("{}://{}", origin_url.scheme(), host_trimmed))
    else {
        return false;
    };
    origin_url.host_str().map(str::to_ascii_lowercase)
        == host_url.host_str().map(str::to_ascii_lowercase)
        && origin_url.port_or_known_default() == host_url.port_or_known_default()
}

async fn proxy_bridge_json(
    client: &reqwest::Client,
    method: Method,
    url: &str,
    body: Option<Value>,
    admin_token: &str,
) -> Response {
    proxy_bridge_json_with_timeout(client, method, url, body, admin_token, None).await
}

async fn proxy_bridge_json_with_timeout(
    client: &reqwest::Client,
    method: Method,
    url: &str,
    body: Option<Value>,
    admin_token: &str,
    timeout: Option<Duration>,
) -> Response {
    let mut req = match method {
        Method::POST | Method::PUT => {
            let mut builder = if method == Method::PUT {
                client.put(url)
            } else {
                client.post(url)
            };
            if let Some(json_body) = body {
                builder = builder.json(&json_body);
            }
            builder
        }
        Method::DELETE => client.delete(url),
        _ => client.get(url),
    };
    if let Some(dur) = timeout {
        req = req.timeout(dur);
    }
    let token = admin_token.trim();
    if !token.is_empty() {
        req = req.bearer_auth(token);
    }
    match req.send().await {
        Ok(resp) => {
            let status =
                StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let bytes = resp.bytes().await.unwrap_or_default();
            (
                status,
                [
                    (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
                    (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                ],
                bytes,
            )
                .into_response()
        }
        Err(err) => {
            warn!("browser-audio-bridge request failed ({url}): {err}");
            (
                StatusCode::BAD_GATEWAY,
                [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
                Json(json!({ "ok": false, "error": "browser_bridge_unavailable" })),
            )
                .into_response()
        }
    }
}

#[derive(Deserialize)]
struct MediaPlaybackModeRequest {
    mode: Option<String>,
    browser_music_service: Option<String>,
    duck_volume: Option<u8>,
    radio_fixed_gain_db: Option<f64>,
}

fn playback_settings_json(settings: MediaPlaybackSettings) -> Value {
    json!({
        "ok": true,
        "mode": settings.mode.as_str(),
        "browser_music_service": settings.browser_music_service.as_str(),
        "service_url": settings.browser_music_service.service_url(),
        "duck_volume": settings.duck_volume,
        "radio_fixed_gain_db": settings.radio_fixed_gain_db,
    })
}

async fn handle_get_media_playback_mode(State(state): State<ServerAppState>) -> Response {
    let settings = state.state_store.media_playback_settings();
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(playback_settings_json(settings)),
    )
        .into_response()
}

async fn handle_clear_media_ducking(State(state): State<ServerAppState>) -> Response {
    if let Some(mc) = state.media_client.read().await.clone() {
        // Keep BrowserBridge ducking intact so Cast TV volume still restores when the turn ends.
        mc.set_paused_by_station(false);
    }
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({ "ok": true })),
    )
        .into_response()
}

async fn handle_set_media_playback_mode(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<MediaPlaybackModeRequest>, JsonRejection>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }
    let Json(req) = match body {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };
    if req.mode.is_none()
        && req.browser_music_service.is_none()
        && req.duck_volume.is_none()
        && req.radio_fixed_gain_db.is_none()
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "missing_mode_or_service" })),
        )
            .into_response();
    }

    let mut updated = state.state_store.media_playback_settings();
    if let Some(raw_mode) = req.mode.as_deref() {
        match MediaPlaybackMode::parse(raw_mode) {
            Some(mode) => updated.mode = mode,
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": format!("invalid_mode: {raw_mode}") })),
                )
                    .into_response();
            }
        }
    }
    if let Some(raw_service) = req.browser_music_service.as_deref() {
        match BrowserMusicService::parse(raw_service) {
            Some(svc) => updated.browser_music_service = svc,
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": format!("invalid_browser_music_service: {raw_service}") })),
                )
                    .into_response();
            }
        }
    }
    if let Some(duck_volume) = req.duck_volume {
        updated.duck_volume = duck_volume;
    }
    if let Some(radio_fixed_gain_db) = req.radio_fixed_gain_db {
        updated.radio_fixed_gain_db = radio_fixed_gain_db;
    }
    if let Err(err) = updated.validate() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": err })),
        )
            .into_response();
    }

    if let Err(err) = save_media_playback_settings(&state.config.media.media_settings_file, &updated)
    {
        warn!(
            "Failed to persist media playback settings to {}: {err}",
            state.config.media.media_settings_file.display()
        );
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": format!("persist_failed: {err}") })),
        )
            .into_response();
    }

    state.state_store.set_media_playback_settings(updated);
    if let Some(mc) = state.media_client.read().await.clone() {
        if req.duck_volume.is_some() {
            mc.set_duck_volume(updated.duck_volume);
        }
        if req.radio_fixed_gain_db.is_some() {
            mc.set_radio_fixed_gain_db(updated.radio_fixed_gain_db);
            // shortcut: fire-and-forget MA radio gain sync (next poll retries if MA is offline), await with ack if UI needs live MA confirmation
            tokio::spawn(async move {
                mc.sync_radio_fixed_gain().await;
            });
        }
    }
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(playback_settings_json(updated)),
    )
        .into_response()
}

#[derive(Deserialize)]
struct MemoryNoteQuery {
    path: String,
    demo: Option<String>,
}

fn is_demo_param(demo: Option<&str>, server_demo_mode: bool) -> bool {
    server_demo_mode
        || demo
            .map(str::trim)
            .is_some_and(|v| !v.is_empty() && v != "0" && v != "false")
}

async fn handle_memory_graph(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
) -> Response {
    if is_demo_param(q.demo.as_deref(), state.config.server.demo_mode) {
        return (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(demo_memory_graph()),
        )
            .into_response();
    }

    let graph = state.memory_store.build_graph().await;
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(graph),
    )
        .into_response()
}

async fn handle_memory_note(
    State(state): State<ServerAppState>,
    Query(q): Query<MemoryNoteQuery>,
) -> Response {
    let raw_key = q.path.trim();
    if raw_key.is_empty()
        || raw_key.contains('\0')
        || raw_key.contains("..")
        || raw_key.starts_with('/')
        || raw_key.contains('\\')
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "invalid_path: traversal or forbidden characters" })),
        )
            .into_response();
    }

    let result = if is_demo_param(q.demo.as_deref(), state.config.server.demo_mode) {
        demo_memory_note(raw_key)
    } else {
        match state.memory_store.read_node_markdown(raw_key).await {
            Ok(note) => Ok(note),
            Err(NoteReadError::NotFound) if raw_key.ends_with(".md") => {
                let vault_path = state.config.memory.obsidian_vault_path.clone();
                let rel_path = raw_key.to_string();
                match tokio::task::spawn_blocking(move || read_vault_note(&vault_path, &rel_path))
                    .await
                {
                    Ok(res) => res,
                    Err(err) => {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "ok": false, "error": format!("note_read_panicked: {err}") })),
                        )
                            .into_response();
                    }
                }
            }
            Err(other) => Err(other),
        }
    };

    match result {
        Ok(note) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(note),
        )
            .into_response(),
        Err(NoteReadError::InvalidPath(msg)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": format!("invalid_path: {msg}") })),
        )
            .into_response(),
        Err(NoteReadError::NotFound) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "note_not_found" })),
        )
            .into_response(),
        Err(NoteReadError::Io(err)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": format!("io_error: {err}") })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct MemorySearchRequest {
    query: String,
    #[serde(default = "default_search_limit")]
    limit: usize,
    #[serde(default)]
    group: Option<String>,
    #[serde(default = "default_true_bool")]
    include_neighbors: bool,
}

fn default_search_limit() -> usize {
    8
}

fn default_true_bool() -> bool {
    true
}

async fn handle_memory_search(
    State(state): State<ServerAppState>,
    Json(req): Json<MemorySearchRequest>,
) -> Response {
    let hits = state
        .memory_store
        .search(
            &req.query,
            req.limit,
            req.group.as_deref(),
            req.include_neighbors,
        )
        .await;
    Json(json!({
        "ok": true,
        "count": hits.len(),
        "results": hits,
    }))
    .into_response()
}

async fn handle_memory_upsert(
    State(state): State<ServerAppState>,
    Json(input): Json<crate::qdrant_memory::UpsertMemoryInput>,
) -> Response {
    if input.title.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "title is required" })),
        )
            .into_response();
    }
    let saved = state.memory_store.upsert_node(input).await;
    Json(json!({
        "ok": true,
        "node": {
            "id": saved.id,
            "group": saved.group,
            "title": saved.title,
            "summary": saved.summary,
            "importance": saved.importance,
            "tags": saved.tags,
            "updated_at": saved.updated_at,
        }
    }))
    .into_response()
}

async fn handle_memory_link(
    State(state): State<ServerAppState>,
    Json(input): Json<crate::qdrant_memory::LinkMemoryInput>,
) -> Response {
    match state.memory_store.link_nodes(input).await {
        Ok(linked) => Json(json!({ "ok": linked })).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn handle_memory_consolidate(State(state): State<ServerAppState>) -> Response {
    let consolidator_opt = state.memory_consolidator.read().await.clone();
    let Some(consolidator) = consolidator_opt else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "memory_consolidator_not_configured" })),
        )
            .into_response();
    };
    match consolidator.flush_now().await {
        Ok(summary) => Json(json!({ "ok": true, "summary": summary })).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct SkillFileQuery {
    path: String,
}

fn skills_error_response(err: SkillsError) -> Response {
    let status = match &err {
        SkillsError::InvalidPath(_) | SkillsError::InvalidSlug(_) => StatusCode::BAD_REQUEST,
        SkillsError::Forbidden(_) => StatusCode::FORBIDDEN,
        SkillsError::NotFound(_) => StatusCode::NOT_FOUND,
        SkillsError::Conflict(_) => StatusCode::CONFLICT,
        SkillsError::PayloadTooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
        SkillsError::Io(_) | SkillsError::Other(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (
        status,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({ "ok": false, "error": err.to_string() })),
    )
        .into_response()
}

async fn build_opencode_reload_status(state: &ServerAppState) -> OpenCodeReloadStatus {
    let fsm = state.dialogue_fsm.read().await.clone();
    let (fsm_state, is_busy, realtime_active) = if let Some(f) = fsm.as_ref() {
        let st = f.state();
        let active_turn = f.active_turn_id().await.is_some();
        let busy = matches!(st, FsmState::Thinking | FsmState::Speaking) || active_turn;
        let rt = f.is_realtime_active().await;
        (st.as_str().to_string(), busy, rt)
    } else {
        ("idle".to_string(), false, false)
    };

    let active_background_tasks = state
        .task_manager
        .read()
        .await
        .as_ref()
        .map(|m| m.list_tasks(false).len())
        .unwrap_or(0);

    OpenCodeReloadStatus {
        fsm_state,
        is_busy,
        realtime_active,
        active_background_tasks,
        last_reload_at: state.skills_manager.last_reload_at(),
        reload_recommended: state.skills_manager.is_reload_recommended(),
    }
}

async fn handle_skills_list(State(state): State<ServerAppState>) -> Response {
    let opencode_status = build_opencode_reload_status(&state).await;
    let mgr = Arc::clone(&state.skills_manager);
    match tokio::task::spawn_blocking(move || mgr.list_skills_tree(opencode_status)).await {
        Ok(tree) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(tree),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": format!("skills_list_panicked: {err}") })),
        )
            .into_response(),
    }
}

async fn handle_skills_get_file(
    State(state): State<ServerAppState>,
    Query(q): Query<SkillFileQuery>,
) -> Response {
    match state.skills_manager.read_skill_file(&q.path).await {
        Ok(file) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(file),
        )
            .into_response(),
        Err(err) => skills_error_response(err),
    }
}

async fn handle_skills_put_file(
    State(state): State<ServerAppState>,
    Json(req): Json<WriteSkillFileRequest>,
) -> Response {
    match state
        .skills_manager
        .write_skill_file(&req.path, &req.content)
        .await
    {
        Ok(resp) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(resp),
        )
            .into_response(),
        Err(err) => skills_error_response(err),
    }
}

async fn handle_skills_create(
    State(state): State<ServerAppState>,
    Json(req): Json<CreateSkillRequest>,
) -> Response {
    match state.skills_manager.create_skill(req).await {
        Ok(resp) => (
            StatusCode::CREATED,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(resp),
        )
            .into_response(),
        Err(err) => skills_error_response(err),
    }
}

async fn handle_skills_delete_file(
    State(state): State<ServerAppState>,
    Query(q): Query<SkillFileQuery>,
) -> Response {
    match state.skills_manager.delete_skill_file(&q.path).await {
        Ok(resp) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(resp),
        )
            .into_response(),
        Err(err) => skills_error_response(err),
    }
}

async fn handle_opencode_reload_status(State(state): State<ServerAppState>) -> Response {
    let status = build_opencode_reload_status(&state).await;
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(status),
    )
        .into_response()
}

async fn handle_opencode_reload(State(state): State<ServerAppState>) -> Response {
    let _reload_guard = state.skills_manager.reload_lock().lock().await;
    let started_at = std::time::Instant::now();

    let mut warnings = state.skills_manager.validate_all_for_reload();
    if let Err(err) = sync_to_opencode_home(
        &state.config.opencode.opencode_home,
        &state.config.opencode.skills_dir,
    ) {
        warnings.push(format!("skills_sync_warning: {err}"));
    }

    let fsm = state.dialogue_fsm.read().await.clone();
    let opencode = match state.opencode_client.read().await.clone() {
        Some(c) => Some(c),
        None => fsm.as_ref().map(|f| Arc::clone(f.opencode_client())),
    };

    let Some(opencode) = opencode else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(OpenCodeReloadResponse {
                ok: false,
                skills_verified: false,
                duration_ms: started_at.elapsed().as_millis() as u64,
                loaded_skills: Vec::new(),
                warnings,
                thread_reset: false,
                realtime_reset: false,
                reloaded_at: chrono::Utc::now().to_rfc3339(),
                error: Some("opencode_client_unavailable".to_string()),
            }),
        )
            .into_response();
    };

    if let Err(err) = opencode.reconnect().await {
        return (
            StatusCode::BAD_GATEWAY,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(OpenCodeReloadResponse {
                ok: false,
                skills_verified: false,
                duration_ms: started_at.elapsed().as_millis() as u64,
                loaded_skills: Vec::new(),
                warnings,
                thread_reset: false,
                realtime_reset: false,
                reloaded_at: chrono::Utc::now().to_rfc3339(),
                error: Some(format!("opencode_reconnect_failed: {err}")),
            }),
        )
            .into_response();
    }

    let (loaded_skills, skills_verified, verify_error) = match opencode.list_skills().await {
        Ok(val) => (parse_opencode_skills_list_response(&val), true, None),
        Err(err) => {
            let msg = format!("skills_list_verification_failed: {err}");
            warnings.push(msg.clone());
            (Vec::new(), false, Some(msg))
        }
    };

    let (thread_reset, realtime_reset) = if let Some(f) = fsm.as_ref() {
        f.shutdown_realtime(None).await;
        f.reset_voice_thread().await;
        f.spawn_warmup_voice_thread();
        (true, true)
    } else {
        (false, false)
    };

    if !skills_verified {
        return (
            StatusCode::BAD_GATEWAY,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(OpenCodeReloadResponse {
                ok: false,
                skills_verified: false,
                duration_ms: started_at.elapsed().as_millis() as u64,
                loaded_skills,
                warnings,
                thread_reset,
                realtime_reset,
                reloaded_at: chrono::Utc::now().to_rfc3339(),
                error: verify_error,
            }),
        )
            .into_response();
    }

    let reloaded_at = state.skills_manager.mark_reloaded();

    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(OpenCodeReloadResponse {
            ok: true,
            skills_verified: true,
            duration_ms: started_at.elapsed().as_millis() as u64,
            loaded_skills,
            warnings,
            thread_reset,
            realtime_reset,
            reloaded_at,
            error: None,
        }),
    )
        .into_response()
}

async fn handle_browser_status(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({
                "active_engine": "chromium",
                "available_engines": [
                    { "id": "chromium", "name": "Chromium", "installed": true, "binary": "/usr/bin/chromium" },
                    { "id": "brave", "name": "Brave", "installed": false, "binary": null },
                    { "id": "chrome", "name": "Google Chrome", "installed": false, "binary": null }
                ],
                "cdp_ready": false,
                "vnc_ready": false,
                "current_url": "",
                "switching": false,
                "demo": true
            })),
        )
            .into_response();
    }
    let url = format!("{}/browser/status", bridge_base_url(&state));
    let token = state.config.server.admin_token.expose();
    proxy_bridge_json(&state.http_client, Method::GET, &url, None, token).await
}

async fn handle_browser_select(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<BrowserSelectRequest>, JsonRejection>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }
    let Json(req) = match body {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };
    let engine = req.engine.trim().to_ascii_lowercase();
    if engine.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "missing_engine" })),
        )
            .into_response();
    }
    let url = format!("{}/browser/select", bridge_base_url(&state));
    let token = state.config.server.admin_token.expose();
    let resp = proxy_bridge_json(
        &state.http_client,
        Method::POST,
        &url,
        Some(json!({ "engine": engine })),
        token,
    )
    .await;
    if resp.status().is_success() {
        let socket_dir = resolve_agent_browser_socket_dir(&state).await;
        reset_agent_browser_sessions(&state.config.opencode.workdir, &socket_dir).await;
    }
    resp
}

async fn handle_browser_restart(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }
    let url = format!("{}/browser/restart", bridge_base_url(&state));
    let token = state.config.server.admin_token.expose();
    let resp = proxy_bridge_json(&state.http_client, Method::POST, &url, None, token).await;
    if resp.status().is_success() {
        let socket_dir = resolve_agent_browser_socket_dir(&state).await;
        reset_agent_browser_sessions(&state.config.opencode.workdir, &socket_dir).await;
    }
    resp
}

async fn handle_browser_clipboard_get(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }
    let url = format!("{}/browser/clipboard", bridge_base_url(&state));
    let token = state.config.server.admin_token.expose();
    proxy_bridge_json(&state.http_client, Method::GET, &url, None, token).await
}

async fn handle_browser_clipboard_post(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<BrowserClipboardPostRequest>, JsonRejection>,
) -> Response {
    if q.demo.as_deref() == Some("degraded") || state.config.server.demo_mode {
        return (
            StatusCode::CONFLICT,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({ "ok": false, "error": "demo_mode" })),
        )
            .into_response();
    }
    let Json(req) = match body {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
                Json(json!({ "ok": false, "error": format!("invalid_json: {err}") })),
            )
                .into_response();
        }
    };
    if req.text.len() > MAX_BROWSER_CLIPBOARD_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({ "ok": false, "error": "payload_too_large" })),
        )
            .into_response();
    }
    let url = format!("{}/browser/clipboard", bridge_base_url(&state));
    let token = state.config.server.admin_token.expose();
    proxy_bridge_json(
        &state.http_client,
        Method::POST,
        &url,
        Some(json!({ "text": req.text })),
        token,
    )
    .await
}

// ---- Browser credentials vault (admin UI) ----
// The vault lives only in browser-audio-bridge; engram-core just forwards admin
// requests with the bridge token. Bodies are never logged (they may hold passwords),
// and the bridge never returns a password in any response.

#[derive(Debug, Default, Deserialize)]
struct BrowserCredentialsMatchQuery {
    url: Option<String>,
    demo: Option<String>,
}

fn browser_credentials_demo_conflict() -> Response {
    (
        StatusCode::CONFLICT,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({ "ok": false, "error": "demo_mode" })),
    )
        .into_response()
}

fn browser_credentials_bad_request(error: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({ "ok": false, "error": error })),
    )
        .into_response()
}

/// Entry ids are generated by the bridge (hex); anything else could smuggle path segments.
fn valid_browser_credential_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn browser_credentials_demo(state: &ServerAppState, demo: Option<&str>) -> bool {
    demo == Some("degraded") || state.config.server.demo_mode
}

async fn handle_browser_credentials_list(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
) -> Response {
    if browser_credentials_demo(&state, q.demo.as_deref()) {
        return browser_credentials_demo_conflict();
    }
    let url = format!("{}/browser/credentials/entries", bridge_base_url(&state));
    let token = state.config.server.admin_token.expose();
    proxy_bridge_json(&state.http_client, Method::GET, &url, None, token).await
}

async fn handle_browser_credentials_create(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    if browser_credentials_demo(&state, q.demo.as_deref()) {
        return browser_credentials_demo_conflict();
    }
    let Ok(Json(body)) = body else {
        // The rejection text can echo the body, so return a fixed code.
        return browser_credentials_bad_request("invalid_json");
    };
    let url = format!("{}/browser/credentials/entries", bridge_base_url(&state));
    let token = state.config.server.admin_token.expose();
    proxy_bridge_json(&state.http_client, Method::POST, &url, Some(body), token).await
}

async fn handle_browser_credentials_update(
    State(state): State<ServerAppState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    if browser_credentials_demo(&state, q.demo.as_deref()) {
        return browser_credentials_demo_conflict();
    }
    if !valid_browser_credential_id(&id) {
        return browser_credentials_bad_request("invalid_id");
    }
    let Ok(Json(body)) = body else {
        return browser_credentials_bad_request("invalid_json");
    };
    let url = format!("{}/browser/credentials/entries/{id}", bridge_base_url(&state));
    let token = state.config.server.admin_token.expose();
    proxy_bridge_json(&state.http_client, Method::PUT, &url, Some(body), token).await
}

async fn handle_browser_credentials_delete(
    State(state): State<ServerAppState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<StatusQuery>,
) -> Response {
    if browser_credentials_demo(&state, q.demo.as_deref()) {
        return browser_credentials_demo_conflict();
    }
    if !valid_browser_credential_id(&id) {
        return browser_credentials_bad_request("invalid_id");
    }
    let url = format!("{}/browser/credentials/entries/{id}", bridge_base_url(&state));
    let token = state.config.server.admin_token.expose();
    proxy_bridge_json(&state.http_client, Method::DELETE, &url, None, token).await
}

fn messenger_error_response(err: MessengerError) -> Response {
    let status = match err {
        MessengerError::InvalidId
        | MessengerError::InvalidName
        | MessengerError::InvalidUrl
        | MessengerError::InvalidNote => StatusCode::BAD_REQUEST,
        MessengerError::DuplicateUrl => StatusCode::CONFLICT,
        MessengerError::NotFound => StatusCode::NOT_FOUND,
        MessengerError::WriteFailed(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(json!({ "ok": false, "error": err.code() }))).into_response()
}

async fn handle_messengers_list(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
) -> Response {
    if browser_credentials_demo(&state, q.demo.as_deref()) {
        return Json(json!({
            "ok": true,
            "entries": [],
            "demo": true,
        }))
        .into_response();
    }
    let entries = state.messengers_store.list();
    Json(json!({ "ok": true, "entries": entries })).into_response()
}

async fn handle_messengers_create(
    State(state): State<ServerAppState>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<MessengerInput>, JsonRejection>,
) -> Response {
    if browser_credentials_demo(&state, q.demo.as_deref()) {
        return browser_credentials_demo_conflict();
    }
    let Ok(Json(input)) = body else {
        return browser_credentials_bad_request("invalid_json");
    };
    match state.messengers_store.create(input) {
        Ok(entry) => (StatusCode::CREATED, Json(json!({ "ok": true, "entry": entry })))
            .into_response(),
        Err(err) => messenger_error_response(err),
    }
}

async fn handle_messengers_update(
    State(state): State<ServerAppState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<StatusQuery>,
    body: Result<Json<MessengerInput>, JsonRejection>,
) -> Response {
    if browser_credentials_demo(&state, q.demo.as_deref()) {
        return browser_credentials_demo_conflict();
    }
    let Ok(Json(input)) = body else {
        return browser_credentials_bad_request("invalid_json");
    };
    match state.messengers_store.update(&id, input) {
        Ok(entry) => Json(json!({ "ok": true, "entry": entry })).into_response(),
        Err(err) => messenger_error_response(err),
    }
}

async fn handle_messengers_delete(
    State(state): State<ServerAppState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<StatusQuery>,
) -> Response {
    if browser_credentials_demo(&state, q.demo.as_deref()) {
        return browser_credentials_demo_conflict();
    }
    match state.messengers_store.delete(&id) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(err) => messenger_error_response(err),
    }
}

async fn handle_browser_credentials_match(
    State(state): State<ServerAppState>,
    Query(q): Query<BrowserCredentialsMatchQuery>,
) -> Response {
    if browser_credentials_demo(&state, q.demo.as_deref()) {
        return browser_credentials_demo_conflict();
    }
    let base = format!("{}/browser/credentials/match", bridge_base_url(&state));
    let Ok(url) = reqwest::Url::parse_with_params(&base, &[("url", q.url.unwrap_or_default())]) else {
        return browser_credentials_bad_request("invalid_url");
    };
    let token = state.config.server.admin_token.expose();
    proxy_bridge_json(&state.http_client, Method::GET, url.as_str(), None, token).await
}

async fn handle_browser_vnc_asset(
    State(state): State<ServerAppState>,
    AxumPath(path): AxumPath<String>,
) -> Response {
    let Some(subpath) = sanitize_vnc_subpath(&path) else {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    };
    let url = format!("{}/vnc/{subpath}", bridge_base_url(&state));
    let mut req = state.http_client.get(&url);
    let token = state.config.server.admin_token.expose().trim();
    if !token.is_empty() {
        req = req.bearer_auth(token);
    }
    match req.send().await {
        Ok(resp) => {
            let status =
                StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let content_type = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| HeaderValue::from_bytes(v.as_bytes()).ok())
                .unwrap_or_else(|| HeaderValue::from_static("application/octet-stream"));
            let bytes = resp.bytes().await.unwrap_or_default();
            (
                status,
                [
                    (header::CONTENT_TYPE, content_type),
                    (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
                ],
                bytes,
            )
                .into_response()
        }
        Err(err) => {
            warn!("noVNC asset proxy failed ({url}): {err}");
            (StatusCode::BAD_GATEWAY, "noVNC upstream unavailable").into_response()
        }
    }
}

async fn handle_browser_vnc_ws(
    State(state): State<ServerAppState>,
    headers: HeaderMap,
    Query(q): Query<VncWsQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if !is_same_origin_ws(&headers) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "ok": false, "error": "origin_forbidden" })),
        )
            .into_response();
    }

    let expected = state.config.server.admin_token.expose().trim().to_string();
    let authorized = is_bearer_authorized(&headers, &expected)
        || q.token
            .as_deref()
            .map(|t| token_matches(&expected, t.trim()))
            .unwrap_or(false);
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))],
            Json(json!({ "ok": false, "error": "unauthorized" })),
        )
            .into_response();
    }

    let upstream_url = bridge_vnc_ws_url(&bridge_base_url(&state));
    ws.protocols(["binary"]).on_upgrade(move |socket| async move {
        relay_vnc_websocket(socket, upstream_url, expected).await;
    })
}

async fn relay_vnc_websocket(
    client_ws: AxumWebSocket,
    upstream_url: String,
    admin_token: String,
) {
    let Ok(mut req) = upstream_url.as_str().into_client_request() else {
        return;
    };
    if let Ok(val) = HeaderValue::from_str("binary") {
        req.headers_mut().insert("Sec-WebSocket-Protocol", val);
    }
    if !admin_token.is_empty() {
        if let Ok(auth_val) = HeaderValue::from_str(&format!("Bearer {admin_token}")) {
            req.headers_mut().insert(header::AUTHORIZATION, auth_val);
        }
    }
    let upstream_ws = match tokio_tungstenite::connect_async(req).await {
        Ok((ws, _)) => ws,
        Err(err) => {
            warn!("Failed to connect to upstream VNC WS ({upstream_url}): {err}");
            return;
        }
    };

    let (mut client_tx, mut client_rx) = client_ws.split();
    let (mut upstream_tx, mut upstream_rx) = upstream_ws.split();

    let c2u = async {
        while let Some(Ok(msg)) = client_rx.next().await {
            let mapped = match msg {
                AxumWsMessage::Binary(b) => TungsteniteMessage::Binary(b),
                AxumWsMessage::Text(t) => TungsteniteMessage::Text(t.to_string().into()),
                AxumWsMessage::Ping(p) => TungsteniteMessage::Ping(p),
                AxumWsMessage::Pong(p) => TungsteniteMessage::Pong(p),
                AxumWsMessage::Close(_) => break,
            };
            if upstream_tx.send(mapped).await.is_err() {
                break;
            }
        }
        let _ = upstream_tx.close().await;
    };

    let u2c = async {
        while let Some(Ok(msg)) = upstream_rx.next().await {
            let mapped = match msg {
                TungsteniteMessage::Binary(b) => AxumWsMessage::Binary(b),
                TungsteniteMessage::Text(t) => AxumWsMessage::Text(t.to_string().into()),
                TungsteniteMessage::Ping(p) => AxumWsMessage::Ping(p),
                TungsteniteMessage::Pong(p) => AxumWsMessage::Pong(p),
                TungsteniteMessage::Close(_) => break,
                TungsteniteMessage::Frame(_) => continue,
            };
            if client_tx.send(mapped).await.is_err() {
                break;
            }
        }
        let _ = client_tx.close().await;
    };

    tokio::select! {
        _ = c2u => {},
        _ = u2c => {},
    }
}

fn cast_hint_ip(config: &AppConfig) -> Option<String> {
    let host = config.server.announce_public_host.trim();
    if let Ok(ip) = validate_rfc1918_ipv4(host) {
        return Some(ip.to_string());
    }
    let base = config.server.announce_public_base_url.trim();
    if !base.is_empty() {
        if let Ok(parsed) = url::Url::parse(base) {
            if let Some(h) = parsed.host_str() {
                if let Ok(ip) = validate_rfc1918_ipv4(h) {
                    return Some(ip.to_string());
                }
            }
        }
    }
    if let Ok(ip) = validate_rfc1918_ipv4(config.station.ip.expose()) {
        return Some(ip.to_string());
    }
    None
}

async fn proxy_bridge_stream(
    client: &reqwest::Client,
    url: &str,
    admin_token: &str,
    content_type: &'static str,
) -> Response {
    let mut req = client.get(url);
    let token = admin_token.trim();
    if !token.is_empty() {
        req = req.bearer_auth(token);
    }
    match req.send().await {
        Ok(resp) => {
            let status =
                StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            if !status.is_success() {
                return (
                    status,
                    [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
                    "Cast stream unavailable",
                )
                    .into_response();
            }
            let body = Body::from_stream(resp.bytes_stream());
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
                    (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                ],
                body,
            )
                .into_response()
        }
        Err(err) => {
            warn!("Cast stream upstream failed ({url}): {err}");
            (
                StatusCode::BAD_GATEWAY,
                [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
                "Cast stream upstream unavailable",
            )
                .into_response()
        }
    }
}

fn with_cast_cors(mut resp: Response) -> Response {
    let headers = resp.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, HEAD, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Range, Content-Type, Accept"),
    );
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Content-Length, Content-Range, Content-Type"),
    );
    resp
}

async fn handle_cast_public_mp4(
    State(state): State<ServerAppState>,
    method: Method,
    AxumPath(session_token): AxumPath<String>,
) -> Response {
    if method == Method::OPTIONS {
        return with_cast_cors(StatusCode::NO_CONTENT.into_response());
    }
    if !state.cast_store.verify_session_token(&session_token) {
        return with_cast_cors((StatusCode::NOT_FOUND, "Not found").into_response());
    }
    if method == Method::HEAD {
        return with_cast_cors(
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, HeaderValue::from_static("video/mp4")),
                    (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                ],
            )
                .into_response(),
        );
    }
    let url = format!("{}/cast/stream.mp4", bridge_base_url(&state));
    with_cast_cors(
        proxy_bridge_stream(
            &state.stream_http_client,
            &url,
            state.config.server.admin_token.expose(),
            "video/mp4",
        )
        .await,
    )
}

async fn handle_cast_public_hls(
    State(state): State<ServerAppState>,
    method: Method,
    AxumPath((session_token, file_name)): AxumPath<(String, String)>,
) -> Response {
    if method == Method::OPTIONS {
        return with_cast_cors(StatusCode::NO_CONTENT.into_response());
    }
    if !state.cast_store.verify_session_token(&session_token)
        || !is_valid_cast_hls_filename(&file_name)
    {
        return with_cast_cors((StatusCode::NOT_FOUND, "Not found").into_response());
    }
    let content_type = if file_name.ends_with(".m3u8") {
        "application/vnd.apple.mpegurl"
    } else if file_name.ends_with(".m4s") {
        "video/iso.segment"
    } else {
        "video/mp2t"
    };
    let url = format!("{}/cast/hls/{file_name}", bridge_base_url(&state));
    if method == Method::HEAD {
        let mut req = state.http_client.head(&url);
        let token = state.config.server.admin_token.expose().trim();
        if !token.is_empty() {
            req = req.bearer_auth(token);
        }
        return with_cast_cors(match req.send().await {
            Ok(resp) => {
                let status = StatusCode::from_u16(resp.status().as_u16())
                    .unwrap_or(StatusCode::BAD_GATEWAY);
                if !status.is_success() {
                    return with_cast_cors(
                        (
                            status,
                            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
                            "",
                        )
                            .into_response(),
                    );
                }
                let mut builder = Response::builder()
                    .status(status)
                    .header(header::CONTENT_TYPE, HeaderValue::from_static(content_type))
                    .header(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                if let Some(len) = resp.headers().get(header::CONTENT_LENGTH) {
                    builder = builder.header(header::CONTENT_LENGTH, len.clone());
                }
                builder.body(Body::empty()).unwrap_or_else(|_| {
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                })
            }
            Err(err) => {
                warn!("Cast HLS HEAD upstream failed ({url}): {err}");
                (
                    StatusCode::BAD_GATEWAY,
                    [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
                    "",
                )
                    .into_response()
            }
        });
    }
    with_cast_cors(
        proxy_bridge_stream(
            &state.http_client,
            &url,
            state.config.server.admin_token.expose(),
            content_type,
        )
        .await,
    )
}

async fn handle_cast_state(State(state): State<ServerAppState>) -> Response {
    let settings = state.cast_store.stream_settings();
    let devices = state.cast_store.devices();
    let mut session = state.cast_store.runtime_snapshot();

    // Best-effort sync with bridge /cast/status
    let url = format!("{}/cast/status", bridge_base_url(&state));
    let mut req = state.http_client.get(&url).timeout(Duration::from_secs(3));
    let token = state.config.server.admin_token.expose().trim();
    if !token.is_empty() {
        req = req.bearer_auth(token);
    }
    let bridge_status = match req.send().await {
        Ok(resp) if resp.status().is_success() => resp.json::<Value>().await.ok(),
        _ => None,
    };
    if let Some(ref bs) = bridge_status {
        reconcile_cast_session_with_bridge(&state.cast_store, bs);
        session = state.cast_store.runtime_snapshot();
    }

    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({
            "ok": true,
            "stream_settings": settings,
            "devices": devices,
            "session": session.to_public_json(),
            "bridge_cast": bridge_status,
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct CastSettingsPatchRequest {
    resolution: Option<String>,
    fps: Option<u16>,
    latency_preset: Option<String>,
    transport: Option<String>,
    audio_output: Option<String>,
    silent_audio_fallback: Option<bool>,
}

fn apply_settings_patch(
    base: &UnifiedStreamSettings,
    patch: &CastSettingsPatchRequest,
) -> Result<UnifiedStreamSettings, String> {
    let mut next = base.clone();
    if let Some(ref r) = patch.resolution {
        next.resolution = CastResolution::from_str_opt(r)
            .ok_or_else(|| format!("Invalid resolution '{r}': expected 1080p or 720p"))?;
    }
    if let Some(fps) = patch.fps {
        next.fps = fps;
    }
    if let Some(ref lp) = patch.latency_preset {
        next.latency_preset = CastLatencyPreset::from_str_opt(lp).ok_or_else(|| {
            format!("Invalid latency_preset '{lp}': expected ultra_low, balanced, or compatible")
        })?;
    }
    if let Some(ref t) = patch.transport {
        next.transport = CastTransport::from_str_opt(t)
            .ok_or_else(|| format!("Invalid transport '{t}': expected auto, fmp4, or hls"))?;
    }
    if let Some(ref ao) = patch.audio_output {
        next.audio_output = CastAudioOutput::from_str_opt(ao)
            .ok_or_else(|| format!("Invalid audio_output '{ao}': expected station or cast"))?;
    }
    if let Some(silent) = patch.silent_audio_fallback {
        next.silent_audio_fallback = silent;
    }
    next.validate()?;
    Ok(next)
}

fn reconcile_cast_session_with_bridge(cast_store: &CastStore, bridge_status: &Value) {
    if cast_store.is_starting() {
        return;
    }
    let session = cast_store.runtime_snapshot();
    if !session.active {
        return;
    }
    let bridge_active = bridge_status
        .get("active")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let ffmpeg_running = bridge_status
        .get("ffmpeg_running")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let bridge_err = bridge_status
        .get("last_error")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if (!bridge_active && session.uptime_sec() > 5) || (bridge_active && !ffmpeg_running) {
        if let Some(err) = bridge_err {
            cast_store.fail_session(err);
        } else if bridge_active && !ffmpeg_running {
            cast_store.fail_session("bridge_ffmpeg_exited".to_string());
        } else {
            cast_store.stop_session();
        }
    }
}

struct CastStartDropGuard<'a> {
    cast_store: &'a CastStore,
    expected_token: String,
    armed: bool,
}

impl<'a> CastStartDropGuard<'a> {
    fn new(cast_store: &'a CastStore, expected_token: String) -> Self {
        Self {
            cast_store,
            expected_token,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CastStartDropGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.cast_store
                .fail_session_if_token(&self.expected_token, "cast_start_cancelled".to_string());
        }
    }
}

async fn start_cast_on_bridge(
    state: &ServerAppState,
    device: &crate::cast::CastDeviceRecord,
    settings: &UnifiedStreamSettings,
) -> Result<crate::cast::CastSessionRuntime, (StatusCode, Value)> {
    let resolved_transport = settings.resolved_transport();
    let token = generate_session_token();
    let media_url = state
        .config
        .server
        .cast_stream_url_for(&token, resolved_transport)
        .map_err(|err| {
            (
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": "announce_public_host_required", "message": err }),
            )
        })?;

    let session = state.cast_store.begin_session(
        device.clone(),
        settings,
        media_url.clone(),
        token.clone(),
    );
    let mut drop_guard = CastStartDropGuard::new(&state.cast_store, token.clone());

    let payload = json!({
        "host": device.host,
        "port": device.port,
        "uuid": device.uuid,
        "model": device.model,
        "name": device.name,
        "media_url": media_url,
        "transport": resolved_transport,
        "resolution": settings.resolution.as_str(),
        "fps": settings.fps,
        "latency_preset": settings.latency_preset.as_str(),
        "audio_output": settings.audio_output.as_str(),
        "silent_audio_fallback": settings.silent_audio_fallback,
    });

    let url = format!("{}/cast/start", bridge_base_url(state));
    let mut req = state
        .http_client
        .post(&url)
        .json(&payload)
        .timeout(Duration::from_secs(35));
    let admin_tok = state.config.server.admin_token.expose().trim();
    if !admin_tok.is_empty() {
        req = req.bearer_auth(admin_tok);
    }
    match req.send().await {
        Ok(resp) => {
            let status =
                StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let body_json = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));
            if status.is_success()
                && body_json.get("ok").and_then(|v| v.as_bool()).unwrap_or(true)
            {
                state.cast_store.finish_starting(&token);
                drop_guard.disarm();
                if settings.audio_output == CastAudioOutput::Cast {
                    if let Some(mc) = state.media_client.read().await.clone() {
                        mc.stop_browser_audio_on_station_if_active().await;
                    }
                }
                Ok(session)
            } else {
                drop_guard.disarm();
                let err_msg = body_json
                    .get("error")
                    .or_else(|| body_json.get("message"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("cast_start_failed")
                    .to_string();
                state
                    .cast_store
                    .fail_session_if_token(&token, err_msg.clone());
                Err((
                    status,
                    json!({ "ok": false, "error": err_msg, "detail": body_json }),
                ))
            }
        }
        Err(err) => {
            drop_guard.disarm();
            let msg = format!("browser_bridge_unavailable: {err}");
            state.cast_store.fail_session_if_token(&token, msg.clone());
            Err((
                StatusCode::BAD_GATEWAY,
                json!({ "ok": false, "error": "browser_bridge_unavailable", "message": msg }),
            ))
        }
    }
}

async fn handle_cast_settings(
    State(state): State<ServerAppState>,
    payload: Result<Json<CastSettingsPatchRequest>, JsonRejection>,
) -> Response {
    let Json(req) = match payload {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "invalid_json", "message": err.body_text() })),
            )
                .into_response();
        }
    };
    let current = state.cast_store.stream_settings();
    let updated = match apply_settings_patch(&current, &req) {
        Ok(s) => s,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "invalid_settings", "message": err })),
            )
                .into_response();
        }
    };
    if let Err(err) = state.cast_store.update_stream_settings(updated.clone()) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": "persist_failed", "message": err.to_string() })),
        )
            .into_response();
    }

    let mut restarted = false;
    let current_session = state.cast_store.runtime_snapshot();
    if current_session.active {
        if let Some(ref dev) = current_session.device {
            if let Err((status, body)) = start_cast_on_bridge(&state, dev, &updated).await {
                return (status, Json(body)).into_response();
            }
            restarted = true;
        }
    }

    let session = state.cast_store.runtime_snapshot();
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({
            "ok": true,
            "stream_settings": updated,
            "restarted_active_cast": restarted,
            "session": session.to_public_json(),
        })),
    )
        .into_response()
}

#[derive(Deserialize, Default)]
struct CastDiscoverRequest {
    subnet_cidr: Option<String>,
}

async fn handle_cast_discover(
    State(state): State<ServerAppState>,
    payload: Option<Json<CastDiscoverRequest>>,
) -> Response {
    let subnet_cidr = match payload.and_then(|Json(p)| p.subnet_cidr) {
        Some(raw) if !raw.trim().is_empty() => match validate_rfc1918_cidr24(&raw) {
            Ok(valid) => Some(valid),
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": "invalid_subnet", "message": err })),
                )
                    .into_response();
            }
        },
        _ => None,
    };
    let hint_ip = cast_hint_ip(&state.config);
    let url = format!("{}/cast/discover", bridge_base_url(&state));
    proxy_bridge_json_with_timeout(
        &state.http_client,
        Method::POST,
        &url,
        Some(json!({
            "subnet_cidr": subnet_cidr,
            "hint_ip": hint_ip,
        })),
        state.config.server.admin_token.expose(),
        Some(Duration::from_secs(35)),
    )
    .await
}

async fn handle_cast_bind_device(
    State(state): State<ServerAppState>,
    payload: Result<Json<BindCastDeviceInput>, JsonRejection>,
) -> Response {
    let Json(input) = match payload {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "invalid_json", "message": err.body_text() })),
            )
                .into_response();
        }
    };
    match state.cast_store.upsert_device(input) {
        Ok(device) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({
                "ok": true,
                "device": device,
                "devices": state.cast_store.devices(),
            })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "invalid_device", "message": err.to_string() })),
        )
            .into_response(),
    }
}

async fn handle_cast_delete_device(
    State(state): State<ServerAppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    match state.cast_store.remove_device(&id) {
        Ok(true) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({
                "ok": true,
                "removed": id,
                "devices": state.cast_store.devices(),
            })),
        )
            .into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "device_not_found" })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": "persist_failed", "message": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize, Default)]
struct CastStartRequest {
    device: Option<String>,
    host: Option<String>,
    resolution: Option<String>,
    fps: Option<u16>,
    latency_preset: Option<String>,
    transport: Option<String>,
    audio_output: Option<String>,
    silent_audio_fallback: Option<bool>,
}

async fn handle_cast_start(
    State(state): State<ServerAppState>,
    payload: Option<Json<CastStartRequest>>,
) -> Response {
    let req = payload.map(|Json(v)| v).unwrap_or_default();
    let device = match state
        .cast_store
        .resolve_target_device(req.device.as_deref(), req.host.as_deref())
    {
        Ok(d) => d,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
    };

    let patch = CastSettingsPatchRequest {
        resolution: req.resolution,
        fps: req.fps,
        latency_preset: req.latency_preset,
        transport: req.transport,
        audio_output: req.audio_output,
        silent_audio_fallback: req.silent_audio_fallback,
    };
    let base_settings = state.cast_store.stream_settings();
    let effective = match apply_settings_patch(&base_settings, &patch) {
        Ok(s) => s,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "invalid_settings", "message": err })),
            )
                .into_response();
        }
    };

    match start_cast_on_bridge(&state, &device, &effective).await {
        Ok(session) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({
                "ok": true,
                "session": session.to_public_json(),
            })),
        )
            .into_response(),
        Err((status, body)) => (status, Json(body)).into_response(),
    }
}

async fn handle_cast_stop(State(state): State<ServerAppState>) -> Response {
    state.cast_store.stop_session();
    let url = format!("{}/cast/stop", bridge_base_url(&state));
    proxy_bridge_json(
        &state.http_client,
        Method::POST,
        &url,
        Some(json!({})),
        state.config.server.admin_token.expose(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_led_patch() {
        let current = LedPanelState::default();

        let valid = LedPatch {
            on: Some(true),
            brightness: Some(0.5),
            rgb: Some([0.0, 0.5, 1.0]),
            effect: Some("Plasma".into()),
            led_speed: Some(1.5),
            vars: None,
            music_visualization: Some("Spectrum".into()),
            voice_indication: Some(true),
        };
        assert!(validate_led_patch(&valid, &current).is_ok());

        // NaN / Inf rejection
        assert!(validate_led_patch(
            &LedPatch { brightness: Some(f32::NAN), ..Default::default() },
            &current
        )
        .is_err());
        assert!(validate_led_patch(
            &LedPatch { led_speed: Some(f32::INFINITY), ..Default::default() },
            &current
        )
        .is_err());
        assert!(validate_led_patch(
            &LedPatch { rgb: Some([0.5, f32::NAN, 0.5]), ..Default::default() },
            &current
        )
        .is_err());

        // Bounds checks
        assert!(validate_led_patch(
            &LedPatch { brightness: Some(1.1), ..Default::default() },
            &current
        )
        .is_err());
        assert!(validate_led_patch(
            &LedPatch { rgb: Some([-0.1, 0.5, 0.5]), ..Default::default() },
            &current
        )
        .is_err());
        assert!(validate_led_patch(
            &LedPatch { led_speed: Some(0.1), ..Default::default() },
            &current
        )
        .is_err());
        assert!(validate_led_patch(
            &LedPatch { led_speed: Some(5.0), ..Default::default() },
            &current
        )
        .is_err());

        // Unsupported effect and music_visualization
        assert!(validate_led_patch(
            &LedPatch { effect: Some("UnknownFx".into()), ..Default::default() },
            &current
        )
        .is_err());
        assert!(validate_led_patch(
            &LedPatch { music_visualization: Some("UnknownViz".into()), ..Default::default() },
            &current
        )
        .is_err());

        // vars validation: must be JSON object and require engine_available
        assert!(validate_led_patch(
            &LedPatch { vars: Some(json!("nope")), ..Default::default() },
            &current
        )
        .is_err());
        assert!(validate_led_patch(
            &LedPatch { vars: Some(json!({ "color": "#0088ff" })), ..Default::default() },
            &current
        )
        .is_err());
        let mut with_engine = current.clone();
        with_engine.engine_available = true;
        assert!(validate_led_patch(
            &LedPatch { vars: Some(json!({ "color": "#0088ff" })), ..Default::default() },
            &with_engine
        )
        .is_ok());
    }

    #[tokio::test]
    async fn test_media_cache_http_range_and_security() {
        use axum::body::to_bytes;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let payload = b"0123456789abcdefghij"; // 20 bytes
        std::fs::write(dir.path().join("track_01.m4a"), payload).unwrap();
        std::fs::write(dir.path().join("empty_01.mp3"), b"").unwrap();

        let mut cfg = AppConfig::default();
        cfg.media.media_cache_dir = dir.path().to_path_buf();
        let srv = EngramHttpServer::new(cfg, StateStore::new(false));
        let router = srv.build_tts_router();

        // 1. 200 OK full GET
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/cache/track_01.m4a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(header::ACCEPT_RANGES).unwrap(), "bytes");
        assert_eq!(resp.headers().get(header::CONTENT_TYPE).unwrap(), "audio/mp4");
        assert_eq!(resp.headers().get(header::CONTENT_LENGTH).unwrap(), "20");
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], payload);

        // 2. HEAD without Range
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::HEAD)
                    .uri("/media/cache/track_01.m4a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(header::CONTENT_LENGTH).unwrap(), "20");
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert!(body.is_empty());

        // 3. 206 Partial Content: bytes=0-9
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/cache/track_01.m4a")
                    .header(header::RANGE, "bytes=0-9")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            resp.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 0-9/20"
        );
        assert_eq!(resp.headers().get(header::CONTENT_LENGTH).unwrap(), "10");
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"0123456789");

        // 4. 206 Partial Content: bytes=10-
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/cache/track_01.m4a")
                    .header(header::RANGE, "bytes=10-")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            resp.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 10-19/20"
        );
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"abcdefghij");

        // 5. 206 Partial Content: bytes=-5
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/cache/track_01.m4a")
                    .header(header::RANGE, "bytes=-5")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            resp.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 15-19/20"
        );
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"fghij");

        // 6. HEAD with Range
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::HEAD)
                    .uri("/media/cache/track_01.m4a")
                    .header(header::RANGE, "bytes=0-3")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers().get(header::CONTENT_LENGTH).unwrap(), "4");
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert!(body.is_empty());

        // 7. 416 Range Not Satisfiable (out of bounds & empty file)
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/cache/track_01.m4a")
                    .header(header::RANGE, "bytes=50-60")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            resp.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes */20"
        );

        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/cache/empty_01.mp3")
                    .header(header::RANGE, "bytes=0-0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            resp.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes */0"
        );

        // 8. Path traversal / invalid filename rejection -> 400 Bad Request
        for bad_name in ["..%2Fsecret.m4a", "bad.txt", "a..b.m4a", "sub%5Cfile.mp3"] {
            let resp = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/media/cache/{bad_name}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "failed for {bad_name}");
        }
    }

    #[tokio::test]
    async fn browser_routes_auth_demo_proxy_and_vnc_ws() {
        use axum::body::to_bytes;
        use axum::extract::ws::WebSocketUpgrade;
        use tower::ServiceExt;

        // 1. Start a mock browser-audio-bridge HTTP + WS server that enforces Bearer token and rejects Origin
        let mock_app = Router::new()
            .route(
                "/browser/status",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()),
                        Some("Bearer secret-token")
                    );
                    assert!(headers.get(header::ORIGIN).is_none());
                    Json(json!({
                        "active_engine": "chromium",
                        "available_engines": [{"id": "chromium", "name": "Chromium", "installed": true, "binary": "/usr/bin/chromium"}],
                        "cdp_ready": true,
                        "vnc_ready": true,
                        "current_url": "https://example.com",
                        "switching": false
                    }))
                }),
            )
            .route(
                "/browser/select",
                post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                    assert_eq!(
                        headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()),
                        Some("Bearer secret-token")
                    );
                    assert!(headers.get(header::ORIGIN).is_none());
                    Json(json!({
                        "ok": true,
                        "active_engine": body["engine"],
                        "cdp_ready": true,
                        "vnc_ready": true
                    }))
                }),
            )
            .route(
                "/browser/restart",
                post(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()),
                        Some("Bearer secret-token")
                    );
                    assert!(headers.get(header::ORIGIN).is_none());
                    Json(json!({ "ok": true, "active_engine": "chromium", "cdp_ready": true, "vnc_ready": true }))
                }),
            )
            .route(
                "/vnc/core/rfb.js",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()),
                        Some("Bearer secret-token")
                    );
                    assert!(headers.get(header::ORIGIN).is_none());
                    (
                        [(header::CONTENT_TYPE, HeaderValue::from_static("application/javascript"))],
                        "export default class RFB {}",
                    )
                }),
            )
            .route(
                "/vnc/ws",
                get(|headers: HeaderMap, ws: WebSocketUpgrade| async move {
                    assert_eq!(
                        headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()),
                        Some("Bearer secret-token")
                    );
                    assert!(headers.get(header::ORIGIN).is_none());
                    ws.protocols(["binary"]).on_upgrade(|mut sock| async move {
                        while let Some(Ok(msg)) = sock.recv().await {
                            if let AxumWsMessage::Binary(b) = msg {
                                let mut out = b"ECHO:".to_vec();
                                out.extend_from_slice(&b);
                                let _ = sock.send(AxumWsMessage::Binary(out.into())).await;
                            }
                        }
                    })
                }),
            );

        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_handle = tokio::spawn(async move {
            let _ = axum::serve(mock_listener, mock_app).await;
        });

        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("secret-token");
        cfg.media.browser_bridge_url = format!("http://{mock_addr}");
        let srv = EngramHttpServer::new(cfg, StateStore::new(false));
        let router = srv.build_admin_router();

        // 2. Auth enforcement: 401 without Bearer token
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/browser/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // 3. Authorized GET /api/browser/status (even if client sends Origin, it is not leaked upstream)
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/browser/status")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::ORIGIN, "http://127.0.0.1:8099")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["active_engine"], "chromium");

        // 4. Authorized POST /api/browser/select and /api/browser/restart
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/browser/select")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"engine":"brave"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["active_engine"], "brave");

        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/browser/restart")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // 5. Demo mode returns mock status and 409 on select
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/browser/status?demo=degraded")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["demo"], true);

        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/browser/select?demo=degraded")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"engine":"brave"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);

        // 6. Static noVNC asset proxy + traversal protection
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/novnc/core/rfb.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let js = to_bytes(resp.into_body(), 4096).await.unwrap();
        assert!(std::str::from_utf8(&js).unwrap().contains("class RFB"));

        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/novnc/../secret.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // 7. Live WebSocket proxy auth & bidirectional relay on /api/browser/vnc/ws
        let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let admin_addr = admin_listener.local_addr().unwrap();
        let admin_handle = tokio::spawn(async move {
            let _ = axum::serve(admin_listener, router).await;
        });

        // Without token -> rejected
        let unauth_ws = tokio_tungstenite::connect_async(format!("ws://{admin_addr}/api/browser/vnc/ws")).await;
        assert!(unauth_ws.is_err());

        // Mismatched, null, or malformed Origin -> 403 Forbidden
        for bad_origin in ["https://evil.example", "null", "not-a-valid-origin"] {
            let mut req = format!("ws://{admin_addr}/api/browser/vnc/ws?token=secret-token")
                .into_client_request()
                .unwrap();
            req.headers_mut()
                .insert(header::ORIGIN, HeaderValue::from_str(bad_origin).unwrap());
            let err = tokio_tungstenite::connect_async(req).await.unwrap_err();
            match err {
                tokio_tungstenite::tungstenite::Error::Http(resp) => {
                    assert_eq!(resp.status(), StatusCode::FORBIDDEN, "expected 403 for {bad_origin}");
                }
                other => panic!("expected HTTP 403 for {bad_origin}, got {other:?}"),
            }
        }

        // With matching Origin and ?token=secret-token -> relays binary frames (without leaking Origin upstream)
        let mut ok_req = format!("ws://{admin_addr}/api/browser/vnc/ws?token=secret-token")
            .into_client_request()
            .unwrap();
        ok_req.headers_mut().insert(
            header::ORIGIN,
            HeaderValue::from_str(&format!("http://{admin_addr}")).unwrap(),
        );
        let (mut ws, _) = tokio_tungstenite::connect_async(ok_req).await.unwrap();
        ws.send(TungsteniteMessage::Binary(b"rfb-ping".to_vec().into()))
            .await
            .unwrap();
        let reply = ws.next().await.unwrap().unwrap();
        assert_eq!(reply, TungsteniteMessage::Binary(b"ECHO:rfb-ping".to_vec().into()));

        admin_handle.abort();
        mock_handle.abort();
    }

    #[tokio::test]
    async fn browser_credentials_routes_proxy_methods_ids_and_query() {
        use axum::body::to_bytes;
        use std::sync::{Arc, Mutex};
        use tower::ServiceExt;

        // The mock bridge records (method, path?query, body) for every request it gets.
        let seen: Arc<Mutex<Vec<(String, String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_mock = Arc::clone(&seen);
        let mock_app = Router::new().fallback(move |req: Request| {
            let seen = Arc::clone(&seen_mock);
            async move {
                assert_eq!(
                    req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()),
                    Some("Bearer secret-token")
                );
                let method = req.method().to_string();
                let uri = req.uri().to_string();
                let bytes = to_bytes(req.into_body(), 1 << 20).await.unwrap();
                let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                seen.lock().unwrap().push((method, uri, body));
                Json(json!({ "ok": true }))
            }
        });
        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_handle = tokio::spawn(async move {
            let _ = axum::serve(mock_listener, mock_app).await;
        });

        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("secret-token");
        cfg.media.browser_bridge_url = format!("http://{mock_addr}");
        let router = EngramHttpServer::new(cfg, StateStore::new(false)).build_admin_router();

        let call = |method: Method, uri: &str, body: Option<Value>, auth: bool| {
            let mut builder = Request::builder().method(method).uri(uri);
            if auth {
                builder = builder.header(header::AUTHORIZATION, "Bearer secret-token");
            }
            let req = match body {
                Some(b) => builder
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(b.to_string()))
                    .unwrap(),
                None => builder.body(Body::empty()).unwrap(),
            };
            router.clone().oneshot(req)
        };

        let resp = call(Method::GET, "/api/browser/credentials", None, false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let resp = call(Method::GET, "/api/browser/credentials?demo=degraded", None, true).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let resp = call(Method::DELETE, "/api/browser/credentials/..%2Fclipboard", None, true)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(seen.lock().unwrap().is_empty(), "rejected requests must not reach the bridge");

        let entry = json!({ "domain": "example.com", "login": "me", "password": "p" });
        for (method, uri, body) in [
            (Method::GET, "/api/browser/credentials", None),
            (Method::POST, "/api/browser/credentials", Some(entry.clone())),
            (Method::PUT, "/api/browser/credentials/abc123", Some(json!({ "note": "n" }))),
            (Method::DELETE, "/api/browser/credentials/abc123", None),
            (Method::GET, "/api/browser/credentials/match?url=https%3A%2F%2Fa.example.com%2F%3Fx%3D1%26y", None),
        ] {
            let resp = call(method, uri, body, true).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        }
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen[0].0, "GET");
        assert_eq!(seen[0].1, "/browser/credentials/entries");
        assert_eq!((seen[1].0.as_str(), seen[1].1.as_str()), ("POST", "/browser/credentials/entries"));
        assert_eq!(seen[1].2, entry);
        assert_eq!((seen[2].0.as_str(), seen[2].1.as_str()), ("PUT", "/browser/credentials/entries/abc123"));
        assert_eq!(seen[2].2, json!({ "note": "n" }));
        assert_eq!((seen[3].0.as_str(), seen[3].1.as_str()), ("DELETE", "/browser/credentials/entries/abc123"));
        let match_url = reqwest::Url::parse(&format!("http://x{}", seen[4].1)).unwrap();
        assert_eq!(match_url.path(), "/browser/credentials/match");
        assert_eq!(
            match_url.query_pairs().find(|(k, _)| k == "url").map(|(_, v)| v.into_owned()),
            Some("https://a.example.com/?x=1&y".to_string())
        );
        mock_handle.abort();
    }

    #[tokio::test]
    async fn browser_clipboard_routes_auth_demo_limit_and_proxy() {
        use axum::body::to_bytes;
        use std::sync::{Arc, Mutex};
        use tower::ServiceExt;

        let shared_clip = Arc::new(Mutex::new(String::new()));
        let clip_get = Arc::clone(&shared_clip);
        let clip_post = Arc::clone(&shared_clip);

        let mock_app = Router::new().route(
            "/browser/clipboard",
            get(move |headers: HeaderMap| {
                let clip_get = Arc::clone(&clip_get);
                async move {
                    assert_eq!(
                        headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()),
                        Some("Bearer secret-token")
                    );
                    assert!(headers.get(header::ORIGIN).is_none());
                    let txt = clip_get.lock().unwrap().clone();
                    Json(json!({ "ok": true, "text": txt, "truncated": false }))
                }
            })
            .post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let clip_post = Arc::clone(&clip_post);
                async move {
                    assert_eq!(
                        headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()),
                        Some("Bearer secret-token")
                    );
                    assert!(headers.get(header::ORIGIN).is_none());
                    let txt = body["text"].as_str().unwrap_or_default().to_string();
                    let bytes = txt.len();
                    *clip_post.lock().unwrap() = txt;
                    Json(json!({ "ok": true, "bytes": bytes }))
                }
            }),
        );

        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_handle = tokio::spawn(async move {
            let _ = axum::serve(mock_listener, mock_app).await;
        });

        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("secret-token");
        cfg.media.browser_bridge_url = format!("http://{mock_addr}");
        let srv = EngramHttpServer::new(cfg.clone(), StateStore::new(false));
        let router = srv.build_admin_router();

        // 1. 401 without Bearer token
        for method in [Method::GET, Method::POST] {
            let resp = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri("/api/browser/clipboard")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }

        // 2. 409 in demo_mode (?demo=degraded and config.server.demo_mode = true)
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/browser/clipboard?demo=degraded")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let mut demo_cfg = cfg.clone();
        demo_cfg.server.demo_mode = true;
        let demo_router = EngramHttpServer::new(demo_cfg, StateStore::new(false)).build_admin_router();
        let resp = demo_router
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/browser/clipboard")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"text":"hi"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        // 3. 413 Payload Too Large (> 262_144 bytes)
        let oversized = "a".repeat(262_145);
        let payload = serde_json::to_string(&json!({ "text": oversized })).unwrap();
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/browser/clipboard")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        // 4. Successful UTF-8 POST + GET proxy with Cache-Control: no-store
        let sample = "Привет ENGRAM 🚀";
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/browser/clipboard")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::ORIGIN, "http://127.0.0.1:8099")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_string(&json!({ "text": sample })).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let body: Value = serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["bytes"], sample.len());

        let resp = router
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/browser/clipboard")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let body: Value = serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["text"], sample);
        assert_eq!(body["truncated"], false);

        mock_handle.abort();
    }

    #[tokio::test]
    async fn reset_agent_browser_sessions_closes_all_and_cleans_stale_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let socket_dir = dir.path().join("agent-browser-sockets");
        std::fs::create_dir_all(&socket_dir).unwrap();
        let log_path = dir.path().join("calls.log");

        // 1. When `close --all` succeeds: clears *.target only, passes AGENT_BROWSER_SOCKET_DIR
        let ok_script = dir.path().join("fake-ab-ok.sh");
        std::fs::write(
            &ok_script,
            format!(
                "#!/bin/sh\necho \"$*|$AGENT_BROWSER_SOCKET_DIR\" >> \"{}\"\nexit 0\n",
                log_path.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&ok_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        std::fs::write(socket_dir.join("default.target"), "t1").unwrap();
        std::fs::write(socket_dir.join("default.sock"), "s").unwrap();
        std::fs::write(socket_dir.join("keep.txt"), "ok").unwrap();

        reset_agent_browser_sessions_with_bin(
            ok_script.to_str().unwrap(),
            dir.path(),
            &socket_dir,
        )
        .await;

        let logged = std::fs::read_to_string(&log_path).unwrap();
        assert_eq!(
            logged.trim(),
            format!("close --all|{}", socket_dir.display())
        );
        assert!(!socket_dir.join("default.target").exists());
        assert!(socket_dir.join("default.sock").exists());
        assert!(socket_dir.join("keep.txt").exists());

        // 2. When `close --all` fails: also cleans orphaned .sock / .pid / .stream files
        let fail_script = dir.path().join("fake-ab-fail.sh");
        std::fs::write(&fail_script, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&fail_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        std::fs::write(socket_dir.join("w1.target"), "t2").unwrap();
        std::fs::write(socket_dir.join("w1.pid"), "1234").unwrap();
        std::fs::write(socket_dir.join("w1.stream"), "9000").unwrap();

        reset_agent_browser_sessions_with_bin(
            fail_script.to_str().unwrap(),
            dir.path(),
            &socket_dir,
        )
        .await;

        assert!(!socket_dir.join("w1.target").exists());
        assert!(!socket_dir.join("default.sock").exists());
        assert!(!socket_dir.join("w1.pid").exists());
        assert!(!socket_dir.join("w1.stream").exists());
        assert!(socket_dir.join("keep.txt").exists());
    }

    #[tokio::test]
    async fn test_media_playback_mode_api_persistence_validation_and_instructions() {
        use axum::body::to_bytes;
        use tower::ServiceExt;
        use crate::config::{
            load_media_playback_settings, BrowserMusicService, MediaPlaybackMode,
            MediaPlaybackSettings,
        };
        use crate::dialogue::fsm::{build_realtime_voice_prompt, build_voice_instructions};

        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("media_settings.json");

        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("secret-token");
        cfg.media.media_settings_file = settings_path.clone();

        let srv = EngramHttpServer::new(cfg, StateStore::new(false));
        let router = srv.build_admin_router();

        // 1. Unauthorized -> 401
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/media/playback-mode")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // 2. Default GET /api/media/playback-mode and /internal/media/playback-mode
        for uri in ["/api/media/playback-mode", "/internal/media/playback-mode"] {
            let resp = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer secret-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body: Value =
                serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
            assert_eq!(body["ok"], true);
            assert_eq!(body["mode"], "link");
            assert_eq!(body["browser_music_service"], "youtube_music");
            assert_eq!(body["service_url"], "https://music.youtube.com");
        }

        // 3. Invalid payloads -> 400
        for bad_json in [
            r#"{"mode":"invalid"}"#,
            r#"{"browser_music_service":"spotify"}"#,
            r#"{}"#,
        ] {
            let resp = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/api/media/playback-mode")
                        .header(header::AUTHORIZATION, "Bearer secret-token")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(bad_json))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        }

        // 4. Demo mode -> 409
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/media/playback-mode?demo=degraded")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"mode":"browser"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);

        // 5. Update mode + service -> persisted & reflected in /api/status
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/media/playback-mode")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"mode":"browser","browser_music_service":"yandex_music"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["mode"], "browser");
        assert_eq!(body["browser_music_service"], "yandex_music");
        assert_eq!(body["service_url"], "https://music.yandex.ru");

        let status_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(status_resp.status(), StatusCode::OK);
        let status_body: Value =
            serde_json::from_slice(&to_bytes(status_resp.into_body(), 65536).await.unwrap())
                .unwrap();
        assert_eq!(status_body["media"]["playback_mode"], "browser");
        assert_eq!(status_body["media"]["browser_music_service"], "yandex_music");
        assert_eq!(
            status_body["media"]["browser_music_service_url"],
            "https://music.yandex.ru"
        );

        // 6. Partial update to auto -> service_url null, mode stays browser
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/media/playback-mode")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"browser_music_service":"auto"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["mode"], "browser");
        assert_eq!(body["browser_music_service"], "auto");
        assert!(body["service_url"].is_null());

        let persisted =
            load_media_playback_settings(&settings_path, MediaPlaybackSettings::default());
        assert_eq!(persisted.mode, MediaPlaybackMode::Browser);
        assert_eq!(persisted.browser_music_service, BrowserMusicService::Auto);

        // 7. Dynamic instructions for local + realtime paths
        let link_instr = build_voice_instructions(MediaPlaybackSettings::default());
        assert!(link_instr.contains("через Music Assistant"));
        let browser_instr = build_voice_instructions(MediaPlaybackSettings {
            mode: MediaPlaybackMode::Browser,
            browser_music_service: BrowserMusicService::YoutubeMusic,
            ..MediaPlaybackSettings::default()
        });
        assert!(browser_instr.contains("https://music.youtube.com"));
        assert!(browser_instr.contains("media_play_browser_audio"));

        let rt_prompt = build_realtime_voice_prompt(
            "Базовый промпт.",
            MediaPlaybackSettings {
                mode: MediaPlaybackMode::Browser,
                browser_music_service: BrowserMusicService::Auto,
                ..MediaPlaybackSettings::default()
            },
        );
        assert!(rt_prompt.contains("Базовый промпт."));
        assert!(rt_prompt.contains("выбирай подходящий музыкальный веб-сервис"));
    }

    #[tokio::test]
    async fn test_voice_mode_api_persistence_and_fallback_reset() {
        use axum::body::to_bytes;
        use tower::ServiceExt;
        use crate::opencode::client::OpenCodeClient;
        use crate::config::{load_voice_settings, VoiceSettings};
        use crate::dialogue::fsm::{DialogueFsm, StationBridge};
        use crate::ml_client::MockMlClient;

        struct NoopStation;
        #[async_trait::async_trait]
        impl StationBridge for NoopStation {
            async fn send_run_start(&self) {}
            async fn send_stt_end(&self, _text: &str) {}
            async fn send_run_end(&self) {}
            async fn announce(
                &self,
                _media_url: &str,
                _text: &str,
                _start_conversation: bool,
                _timeout: std::time::Duration,
            ) -> bool {
                true
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let voice_settings_path = dir.path().join("voice_settings.json");

        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("secret-token");
        cfg.voice.voice_settings_file = voice_settings_path.clone();
        cfg.voice.realtime_api_key = crate::config::SecretString::secret("sk-test-alibaba");

        let store = StateStore::new(false);
        store.update_voice(|v| {
            v.realtime_status = "fallback".to_string();
            v.realtime_last_fallback_reason = Some("previous error".to_string());
        });

        let srv = Arc::new(EngramHttpServer::new(cfg.clone(), store.clone()));
        let ml = Arc::new(MockMlClient::from_voice_config(&cfg.voice));
        let opencode = OpenCodeClient::new(cfg.opencode.clone(), Some(store.clone()), None);
        let fsm = DialogueFsm::new(
            cfg.dialogue.clone(),
            store.clone(),
            ml,
            opencode,
            Arc::new(NoopStation),
            srv.clips(),
            None,
            None,
            None,
            true,
        )
        .await;
        srv.set_dialogue_fsm(fsm).await;

        let router = srv.build_admin_router();
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/voice/mode")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"mode":"realtime"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["voice"]["pipeline_mode"], "realtime");
        assert_eq!(body["voice"]["realtime_status"], "inactive");
        assert!(body["voice"]["realtime_last_fallback_reason"].is_null());

        let persisted = load_voice_settings(&voice_settings_path, VoiceSettings::default());
        assert_eq!(persisted.pipeline_mode, VoicePipelineMode::Realtime);
    }

    #[tokio::test]
    async fn test_opencode_credentials_and_voice_mode_alibaba_guard() {
        use axum::body::to_bytes;
        use tower::ServiceExt;
        use crate::dialogue::fsm::StationBridge;

        struct NoopStation;
        #[async_trait::async_trait]
        impl StationBridge for NoopStation {
            async fn send_run_start(&self) {}
            async fn send_stt_end(&self, _text: &str) {}
            async fn send_run_end(&self) {}
            async fn announce(
                &self,
                _media_url: &str,
                _text: &str,
                _start_conversation: bool,
                _timeout: std::time::Duration,
            ) -> bool {
                true
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let yaml_path = dir.path().join("engram.yaml");
        let voice_settings_path = dir.path().join("voice_settings.json");
        std::fs::write(
            &yaml_path,
            "voice:\n  pipeline_mode: \"local\"\n  realtime:\n    api_key: \"\"\nopencode:\n  api_key: \"\"\n  workspace_id: \"\"\n",
        )
        .unwrap();

        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("adm-secret");
        cfg.voice.voice_settings_file = voice_settings_path.clone();
        cfg.opencode.mock_mode = true;

        let store = StateStore::new(false);
        let srv = Arc::new(EngramHttpServer::new(cfg.clone(), store.clone()));
        srv.set_yaml_config_path(Some(yaml_path.clone())).await;

        let ml = Arc::new(crate::ml_client::MockMlClient::from_voice_config(&cfg.voice));
        let opencode = OpenCodeClient::new(cfg.opencode.clone(), Some(store.clone()), None);
        opencode.start().await.unwrap();
        let fsm = DialogueFsm::new(
            cfg.dialogue.clone(),
            store.clone(),
            ml,
            Arc::clone(&opencode),
            Arc::new(NoopStation),
            srv.clips(),
            None,
            None,
            None,
            true,
        )
        .await;
        fsm.configure_voice(cfg.voice.clone()).await;
        srv.set_dialogue_fsm(Arc::clone(&fsm)).await;
        srv.set_opencode_client(Arc::clone(&opencode)).await;

        let router = srv.build_admin_router();

        // 1. Realtime voice mode rejected when Alibaba API key is missing
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/voice/mode")
                    .header(header::AUTHORIZATION, "Bearer adm-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"mode":"realtime"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["ok"], false);
        assert_eq!(
            body["error"],
            "Alibaba Cloud API key is required for Realtime voice mode. Configure voice.realtime.api_key in Services & Account."
        );

        // 2. Unauthenticated POST /api/opencode/credentials is rejected
        let unauth = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/opencode/credentials")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"opencode_api_key":"sk-oc-1"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 3. Save both keys + workspace_id to YAML; secrets must not leak in response or /api/status
        let save_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/opencode/credentials")
                    .header(header::AUTHORIZATION, "Bearer adm-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"opencode_api_key":"sk-oc-secret-99","alibaba_api_key":"sk-ali-secret-77","workspace_id":"ws-42"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(save_resp.status(), StatusCode::OK);
        let save_bytes = to_bytes(save_resp.into_body(), 4096).await.unwrap();
        let save_text = String::from_utf8_lossy(&save_bytes);
        assert!(!save_text.contains("sk-oc-secret-99"));
        assert!(!save_text.contains("sk-ali-secret-77"));
        let save_json: Value = serde_json::from_slice(&save_bytes).unwrap();
        assert_eq!(save_json["ok"], true);
        assert_eq!(save_json["opencode_api_key_set"], true);
        assert_eq!(save_json["alibaba_api_key_set"], true);
        assert_eq!(save_json["workspace_id"], "ws-42");

        // Verify YAML on disk persisted both keys
        let env_disk = crate::yaml_config::YamlConfig::load_file(&yaml_path)
            .unwrap()
            .to_env_map();
        assert_eq!(
            env_disk.get("OPENCODE_API_KEY").map(String::as_str),
            Some("sk-oc-secret-99")
        );
        assert_eq!(
            env_disk.get("REALTIME_API_KEY").map(String::as_str),
            Some("sk-ali-secret-77")
        );
        assert_eq!(
            env_disk.get("OPENCODE_WORKSPACE_ID").map(String::as_str),
            Some("ws-42")
        );

        // Verify /api/status never leaks secrets and reports flags accurately
        let st_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(st_resp.status(), StatusCode::OK);
        let st_bytes = to_bytes(st_resp.into_body(), 65536).await.unwrap();
        let st_text = String::from_utf8_lossy(&st_bytes);
        assert!(!st_text.contains("sk-oc-secret-99"));
        assert!(!st_text.contains("sk-ali-secret-77"));
        let st_json: Value = serde_json::from_slice(&st_bytes).unwrap();
        assert_eq!(st_json["opencode"]["opencode_api_key_set"], true);
        assert_eq!(st_json["opencode"]["alibaba_api_key_set"], true);
        assert_eq!(st_json["opencode"]["workspace_id"], "ws-42");
        assert_eq!(st_json["voice"]["realtime_configured"], true);

        // 4. Now enabling realtime voice mode succeeds
        let rt_ok = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/voice/mode")
                    .header(header::AUTHORIZATION, "Bearer adm-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"mode":"realtime"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rt_ok.status(), StatusCode::OK);

        // 5. Clearing Alibaba key coerces pipeline_mode back to local and blocks realtime again
        let clear_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/opencode/credentials")
                    .header(header::AUTHORIZATION, "Bearer adm-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"alibaba_api_key":""}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(clear_resp.status(), StatusCode::OK);
        let clear_json: Value =
            serde_json::from_slice(&to_bytes(clear_resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(clear_json["opencode_api_key_set"], true);
        assert_eq!(clear_json["alibaba_api_key_set"], false);
        assert_eq!(fsm.pipeline_mode().await, VoicePipelineMode::Local);

        let rt_blocked = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/voice/mode")
                    .header(header::AUTHORIZATION, "Bearer adm-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"mode":"realtime"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rt_blocked.status(), StatusCode::BAD_REQUEST);

        opencode.stop().await;
    }

    #[tokio::test]
    async fn test_voice_local_settings_validation_persist_and_live_vad() {
        use axum::body::to_bytes;
        use tower::ServiceExt;

        struct NoopStation;
        #[async_trait]
        impl crate::dialogue::fsm::StationBridge for NoopStation {
            async fn send_run_start(&self) {}
            async fn send_stt_end(&self, _text: &str) {}
            async fn send_run_end(&self) {}
            async fn announce(
                &self,
                _media_url: &str,
                _text: &str,
                _start_conversation: bool,
                _timeout: Duration,
            ) -> bool {
                true
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let yaml_path = dir.path().join("engram.yaml");
        std::fs::write(
            &yaml_path,
            "# keep header\nstation:\n  ip: \"192.0.2.10\"\nvoice:\n  pipeline_mode: \"local\"\n  vad:\n    threshold: 0.5\n    min_speech_ms: 150\n    silence_end_ms: 700\n    no_speech_timeout_sec: 6.0\n    max_utterance_sec: 45.0\n  stt:\n    engine: \"gigaam_onnx\"\n    model: \"v4_e2e_ctc\"\n    quantization: \"int8\"\n  tts:\n    engine: \"supertonic\"\n    voice: \"F1\"\n    speed: 1.05\n    steps: 5\n    sample_rate: 24000\nopencode:\n  api_key: \"sk-never-leak-this\"\n",
        )
        .unwrap();

        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("adm-secret");
        cfg.opencode.mock_mode = true;

        let store = StateStore::new(false);
        let srv = Arc::new(EngramHttpServer::new(cfg.clone(), store.clone()));
        srv.set_yaml_config_path(Some(yaml_path.clone())).await;

        let ml = Arc::new(crate::ml_client::MockMlClient::from_voice_config(&cfg.voice));
        let opencode = OpenCodeClient::new(cfg.opencode.clone(), Some(store.clone()), None);
        opencode.start().await.unwrap();
        let fsm = DialogueFsm::new(
            cfg.dialogue.clone(),
            store.clone(),
            ml,
            Arc::clone(&opencode),
            Arc::new(NoopStation),
            srv.clips(),
            None,
            None,
            None,
            true,
        )
        .await;
        fsm.configure_voice(cfg.voice.clone()).await;
        srv.set_dialogue_fsm(Arc::clone(&fsm)).await;

        let router = srv.build_admin_router();

        // 1. GET returns current local settings without secrets
        let get_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/voice/local-settings")
                    .header(header::AUTHORIZATION, "Bearer adm-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        let get_bytes = to_bytes(get_resp.into_body(), 16384).await.unwrap();
        assert!(!String::from_utf8_lossy(&get_bytes).contains("sk-never-leak-this"));
        let get_json: Value = serde_json::from_slice(&get_bytes).unwrap();
        assert_eq!(get_json["ok"], true);
        assert_eq!(get_json["settings"]["vad"]["threshold"], 0.45);
        assert_eq!(get_json["settings"]["tts"]["voice"], "F1");
        assert_eq!(get_json["settings"]["tts"]["normalization"], "tts");
        assert_eq!(get_json["settings"]["tts"]["chunker"]["min_first_chars"], 36);
        assert_eq!(get_json["settings"]["tts"]["chunker"]["min_first_words"], 5);
        assert_eq!(get_json["settings"]["tts"]["chunker"]["min_next_chars"], 12);
        assert_eq!(get_json["settings"]["tts"]["chunker"]["clause_split_chars"], 80);
        assert_eq!(get_json["settings"]["tts"]["chunker"]["short_message_max_chars"], 60);

        // 2. Unauthenticated POST is rejected with 401
        let unauth_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/voice/local-settings")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"vad":{"threshold":0.6}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_resp.status(), StatusCode::UNAUTHORIZED);

        // 3. Out-of-range / invalid enum values return 400
        for bad_body in [
            r#"{"vad":{"threshold":0.99}}"#,
            r#"{"vad":{"min_speech_ms":10}}"#,
            r#"{"stt":{"engine":"unknown_stt"}}"#,
            r#"{"stt":{"quantization":"fp16"}}"#,
            r#"{"tts":{"engine":"invalid_tts"}}"#,
            r#"{"tts":{"voice":"Z9"}}"#,
            r#"{"tts":{"speed":3.0}}"#,
            r#"{"tts":{"steps":0}}"#,
            r#"{"tts":{"sample_rate":8000}}"#,
            r#"{"tts":{"normalization":"bogus"}}"#,
            r#"{"tts":{"chunker":{"min_first_chars":9}}}"#,
            r#"{"tts":{"chunker":{"min_first_chars":151}}}"#,
            r#"{"tts":{"chunker":{"min_first_words":0}}}"#,
            r#"{"tts":{"chunker":{"min_first_words":13}}}"#,
            r#"{"tts":{"chunker":{"min_next_chars":9}}}"#,
            r#"{"tts":{"chunker":{"min_next_chars":251}}}"#,
            r#"{"tts":{"chunker":{"clause_split_chars":29}}}"#,
            r#"{"tts":{"chunker":{"clause_split_chars":351}}}"#,
            r#"{"tts":{"chunker":{"short_message_max_chars":19}}}"#,
            r#"{"tts":{"chunker":{"short_message_max_chars":301}}}"#,
        ] {
            let bad = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/api/voice/local-settings")
                        .header(header::AUTHORIZATION, "Bearer adm-secret")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(bad_body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(bad.status(), StatusCode::BAD_REQUEST, "body={bad_body}");
        }

        // 4. VAD-only update persists to YAML, applies live to FSM, and does NOT require worker restart
        let vad_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/voice/local-settings")
                    .header(header::AUTHORIZATION, "Bearer adm-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"vad":{"threshold":0.65,"min_speech_ms":220,"silence_end_ms":850,"no_speech_timeout_sec":7.5,"max_utterance_sec":50.0}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(vad_resp.status(), StatusCode::OK);
        let vad_json: Value =
            serde_json::from_slice(&to_bytes(vad_resp.into_body(), 16384).await.unwrap()).unwrap();
        assert_eq!(vad_json["ok"], true);
        assert_eq!(vad_json["applied_live"], true);
        assert_eq!(vad_json["restart_required"], false);
        assert_eq!(fsm.local_voice_settings().await.vad.threshold, 0.65);
        assert_eq!(fsm.local_voice_settings().await.vad.min_speech_ms, 220);

        // 5. STT + TTS update hot-reloads ml-worker (restart_required=false), updates StateStore, and persists to YAML
        let stt_tts_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/voice/local-settings")
                    .header(header::AUTHORIZATION, "Bearer adm-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"stt":{"engine":"faster_whisper","model":"small","quantization":"none"},"tts":{"engine":"supertonic","voice":"M2","speaker":"kseniya","speed":1.25,"steps":12,"sample_rate":44100}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stt_tts_resp.status(), StatusCode::OK);
        let stt_tts_json: Value =
            serde_json::from_slice(&to_bytes(stt_tts_resp.into_body(), 16384).await.unwrap())
                .unwrap();
        assert_eq!(stt_tts_json["ok"], true);
        assert_eq!(stt_tts_json["applied_live"], true);
        assert_eq!(stt_tts_json["restart_required"], false);
        assert!(stt_tts_json.get("reload_error").is_none());
        assert_eq!(stt_tts_json["settings"]["tts"]["voice"], "M2");
        assert_eq!(stt_tts_json["settings"]["tts"]["steps"], 12);
        let snap = store.snapshot(None, None, false);
        assert_eq!(snap["voice"]["stt_engine"], "faster_whisper:small");
        assert_eq!(snap["voice"]["tts_engine"], "supertonic:M2");
        assert!(snap["voice"]["tts_detail"]
            .as_str()
            .unwrap_or("")
            .contains("voice=M2"));
        assert!(snap["voice"]["tts_detail"]
            .as_str()
            .unwrap_or("")
            .contains("steps=12"));

        let disk_raw = std::fs::read_to_string(&yaml_path).unwrap();
        assert!(disk_raw.contains("# keep header"));
        assert!(disk_raw.contains("sk-never-leak-this"));
        let disk_env = crate::yaml_config::YamlConfig::load_file(&yaml_path)
            .unwrap()
            .to_env_map();
        assert_eq!(disk_env.get("VAD_THRESHOLD").map(String::as_str), Some("0.65"));
        assert_eq!(disk_env.get("STT_ENGINE").map(String::as_str), Some("faster_whisper"));
        assert_eq!(disk_env.get("TTS_VOICE").map(String::as_str), Some("M2"));
        assert_eq!(disk_env.get("TTS_SPEED").map(String::as_str), Some("1.25"));
        assert_eq!(disk_env.get("TTS_SUPERTONIC_STEPS").map(String::as_str), Some("12"));
        assert_eq!(disk_env.get("TTS_SAMPLE_RATE").map(String::as_str), Some("44100"));

        // 6. When ml-worker reload fails, YAML is still saved and response sets restart_required=true + reload_error
        struct OfflineReloadMl(crate::ml_client::MockMlClient);
        #[async_trait]
        impl crate::ml_client::MlBackend for OfflineReloadMl {
            async fn healthz(&self) -> anyhow::Result<bool> {
                self.0.healthz().await
            }
            async fn readyz(&self) -> anyhow::Result<crate::ml_client::MlReadyzResponse> {
                self.0.readyz().await
            }
            async fn vad_reset(&self, session_id: &str) -> anyhow::Result<()> {
                self.0.vad_reset(session_id).await
            }
            async fn vad_frame(
                &self,
                session_id: &str,
                pcm16: &[u8],
            ) -> anyhow::Result<crate::ml_client::VadDecision> {
                self.0.vad_frame(session_id, pcm16).await
            }
            async fn stt_transcribe(
                &self,
                pcm16: &[u8],
                sample_rate: u32,
            ) -> anyhow::Result<crate::ml_client::SttResult> {
                self.0.stt_transcribe(pcm16, sample_rate).await
            }
            async fn tts_synthesize(&self, text: &str) -> anyhow::Result<crate::ml_client::TtsAudio> {
                self.0.tts_synthesize(text).await
            }
            fn tts_sample_rate(&self) -> u32 {
                self.0.tts_sample_rate()
            }
            async fn reload_config(
                &self,
                _settings: &VoiceLocalSettings,
            ) -> anyhow::Result<crate::ml_client::MlConfigReloadResponse> {
                Err(anyhow::anyhow!("ml-worker offline"))
            }
        }
        let offline_ml = Arc::new(OfflineReloadMl(
            crate::ml_client::MockMlClient::from_voice_config(&cfg.voice),
        ));
        let offline_fsm = DialogueFsm::new(
            cfg.dialogue.clone(),
            store.clone(),
            offline_ml,
            Arc::clone(&opencode),
            Arc::new(NoopStation),
            srv.clips(),
            None,
            None,
            None,
            true,
        )
        .await;
        offline_fsm.configure_voice(cfg.voice.clone()).await;
        srv.set_dialogue_fsm(Arc::clone(&offline_fsm)).await;

        let err_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/voice/local-settings")
                    .header(header::AUTHORIZATION, "Bearer adm-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"tts":{"voice":"F4"}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(err_resp.status(), StatusCode::OK);
        let err_json: Value =
            serde_json::from_slice(&to_bytes(err_resp.into_body(), 16384).await.unwrap()).unwrap();
        assert_eq!(err_json["ok"], true);
        assert_eq!(err_json["restart_required"], true);
        assert_eq!(err_json["reload_error"], "ml-worker offline");
        let disk_env_after = crate::yaml_config::YamlConfig::load_file(&yaml_path)
            .unwrap()
            .to_env_map();
        assert_eq!(disk_env_after.get("TTS_VOICE").map(String::as_str), Some("F4"));

        // 7. Changing ONLY tts.normalization applies live without calling ml-worker reload (restart_required=false even when ml-worker is offline)
        let norm_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/voice/local-settings")
                    .header(header::AUTHORIZATION, "Bearer adm-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"tts":{"normalization":"chat_and_tts"}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(norm_resp.status(), StatusCode::OK);
        let norm_json: Value =
            serde_json::from_slice(&to_bytes(norm_resp.into_body(), 16384).await.unwrap()).unwrap();
        assert_eq!(norm_json["ok"], true);
        assert_eq!(norm_json["applied_live"], true);
        assert_eq!(norm_json["restart_required"], false);
        assert!(norm_json.get("reload_error").is_none());
        assert_eq!(norm_json["settings"]["tts"]["normalization"], "chat_and_tts");
        let disk_env_norm = crate::yaml_config::YamlConfig::load_file(&yaml_path)
            .unwrap()
            .to_env_map();
        assert_eq!(
            disk_env_norm.get("TTS_NORMALIZATION").map(String::as_str),
            Some("chat_and_tts")
        );

        // 8. Changing ONLY tts.chunker applies live without calling ml-worker reload (restart_required=false even when ml-worker is offline)
        let chunker_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/voice/local-settings")
                    .header(header::AUTHORIZATION, "Bearer adm-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"tts":{"chunker":{"min_first_chars":18,"min_first_words":2,"min_next_chars":20,"clause_split_chars":110,"short_message_max_chars":45}}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(chunker_resp.status(), StatusCode::OK);
        let chunker_json: Value =
            serde_json::from_slice(&to_bytes(chunker_resp.into_body(), 16384).await.unwrap())
                .unwrap();
        assert_eq!(chunker_json["ok"], true);
        assert_eq!(chunker_json["applied_live"], true);
        assert_eq!(chunker_json["restart_required"], false);
        assert!(chunker_json.get("reload_error").is_none());
        assert_eq!(chunker_json["settings"]["tts"]["chunker"]["min_first_chars"], 18);
        assert_eq!(chunker_json["settings"]["tts"]["chunker"]["min_first_words"], 2);
        assert_eq!(chunker_json["settings"]["tts"]["chunker"]["min_next_chars"], 20);
        assert_eq!(chunker_json["settings"]["tts"]["chunker"]["clause_split_chars"], 110);
        assert_eq!(chunker_json["settings"]["tts"]["chunker"]["short_message_max_chars"], 45);
        assert_eq!(
            offline_fsm.local_voice_settings().await.tts.chunker,
            crate::config::TtsChunkerSettings {
                min_first_chars: 18,
                min_first_words: 2,
                min_next_chars: 20,
                clause_split_chars: 110,
                short_message_max_chars: 45,
            }
        );
        let disk_env_chunker = crate::yaml_config::YamlConfig::load_file(&yaml_path)
            .unwrap()
            .to_env_map();
        assert_eq!(
            disk_env_chunker
                .get("TTS_CHUNKER_MIN_FIRST_CHARS")
                .map(String::as_str),
            Some("18")
        );
        assert_eq!(
            disk_env_chunker
                .get("TTS_CHUNKER_MIN_FIRST_WORDS")
                .map(String::as_str),
            Some("2")
        );
        assert_eq!(
            disk_env_chunker
                .get("TTS_CHUNKER_MIN_NEXT_CHARS")
                .map(String::as_str),
            Some("20")
        );
        assert_eq!(
            disk_env_chunker
                .get("TTS_CHUNKER_CLAUSE_SPLIT_CHARS")
                .map(String::as_str),
            Some("110")
        );
        assert_eq!(
            disk_env_chunker
                .get("TTS_CHUNKER_SHORT_MESSAGE_MAX_CHARS")
                .map(String::as_str),
            Some("45")
        );

        opencode.stop().await;
    }

    #[tokio::test]
    async fn test_voice_output_gain_get_post_validation_and_yaml_persistence() {
        use axum::body::to_bytes;
        use tower::ServiceExt;

        struct NoopStation;
        #[async_trait]
        impl crate::dialogue::fsm::StationBridge for NoopStation {
            async fn send_run_start(&self) {}
            async fn send_stt_end(&self, _text: &str) {}
            async fn send_run_end(&self) {}
            async fn announce(
                &self,
                _media_url: &str,
                _text: &str,
                _start_conversation: bool,
                _timeout: Duration,
            ) -> bool {
                true
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let yaml_path = dir.path().join("engram.yaml");
        std::fs::write(
            &yaml_path,
            r#"# keep comment
voice:
  pipeline_mode: "realtime"
  realtime:
    api_key: "sk-never-leak-gain"
    output_gain: 3.0
"#,
        )
        .unwrap();

        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("adm-gain-token");
        cfg.voice.realtime_output_gain = 3.0;

        let store = StateStore::new(false);
        let srv = EngramHttpServer::new(cfg.clone(), store.clone());
        srv.set_yaml_config_path(Some(yaml_path.clone())).await;

        let ml: Arc<dyn crate::ml_client::MlBackend> =
            Arc::new(crate::ml_client::MockMlClient::from_voice_config(&cfg.voice));
        let mut oc_cfg = cfg.opencode.clone();
        oc_cfg.mock_mode = true;
        let opencode = OpenCodeClient::new(oc_cfg, Some(store.clone()), None);
        opencode.start().await.unwrap();
        let fsm = crate::dialogue::fsm::DialogueFsm::new(
            cfg.dialogue.clone(),
            store.clone(),
            ml,
            Arc::clone(&opencode),
            Arc::new(NoopStation),
            srv.clips(),
            None,
            None,
            None,
            true,
        )
        .await;
        fsm.configure_voice(cfg.voice.clone()).await;
        srv.set_dialogue_fsm(Arc::clone(&fsm)).await;

        let router = srv.build_admin_router();

        // 1. GET returns current output_gain and bounds without secrets
        let get_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/voice/output-gain")
                    .header(header::AUTHORIZATION, "Bearer adm-gain-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        let get_bytes = to_bytes(get_resp.into_body(), 16384).await.unwrap();
        assert!(!String::from_utf8_lossy(&get_bytes).contains("sk-never-leak-gain"));
        let get_json: Value = serde_json::from_slice(&get_bytes).unwrap();
        assert_eq!(get_json["ok"], true);
        assert_eq!(get_json["output_gain"], 3.0);
        assert_eq!(get_json["min"], 0.5);
        assert_eq!(get_json["max"], 10.0);

        // 2. Unauthenticated POST is rejected with 401
        let unauth_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/voice/output-gain")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"output_gain":5.0}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_resp.status(), StatusCode::UNAUTHORIZED);

        // 3. Out-of-range values return 400
        for bad_body in [r#"{"output_gain":0.4}"#, r#"{"output_gain":10.1}"#] {
            let bad = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/api/voice/output-gain")
                        .header(header::AUTHORIZATION, "Bearer adm-gain-token")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(bad_body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(bad.status(), StatusCode::BAD_REQUEST, "body={bad_body}");
        }

        // 4. Valid POST persists to engram.yaml, updates FSM & StateStore live, and GET returns it
        let post_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/voice/output-gain")
                    .header(header::AUTHORIZATION, "Bearer adm-gain-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"output_gain":5.5}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_resp.status(), StatusCode::OK);
        let post_json: Value =
            serde_json::from_slice(&to_bytes(post_resp.into_body(), 16384).await.unwrap()).unwrap();
        assert_eq!(post_json["ok"], true);
        assert_eq!(post_json["output_gain"], 5.5);
        assert_eq!(post_json["applied_live"], true);
        assert!((fsm.realtime_output_gain().await - 5.5).abs() < f32::EPSILON);
        assert_eq!(store.snapshot(None, None, false)["voice"]["realtime_output_gain"], 5.5);

        let disk_raw = std::fs::read_to_string(&yaml_path).unwrap();
        assert!(disk_raw.contains("# keep comment"));
        assert!(disk_raw.contains("sk-never-leak-gain"));
        let disk_env = crate::yaml_config::YamlConfig::load_file(&yaml_path)
            .unwrap()
            .to_env_map();
        assert_eq!(
            disk_env.get("REALTIME_OUTPUT_GAIN").map(String::as_str),
            Some("5.5")
        );

        let get_after = router
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/voice/output-gain")
                    .header(header::AUTHORIZATION, "Bearer adm-gain-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_after.status(), StatusCode::OK);
        let after_json: Value =
            serde_json::from_slice(&to_bytes(get_after.into_body(), 16384).await.unwrap()).unwrap();
        assert_eq!(after_json["output_gain"], 5.5);

        opencode.stop().await;
    }

    #[tokio::test]
    async fn test_activity_stream_snapshot_coalescing_and_lag_resync() {
        let store = StateStore::new(false);
        let rx = store.subscribe_activity();
        let initial = store.activity_snapshot(None);
        let mut out_rx = spawn_activity_coalescer(rx, initial, Duration::from_millis(60));

        // 1. Immediate snapshot
        let first = out_rx.recv().await.unwrap().unwrap();
        let first_debug = format!("{first:?}");
        assert!(first_debug.contains("snapshot"));

        // 2. Burst of active_turn updates should coalesce into 1 active_turn event
        for i in 0..5 {
            store.set_active_turn(Some(ActiveTurnSnapshot {
                turn_id: "t-1".into(),
                phase: "thinking".into(),
                started_at: 1000,
                reasoning_text: format!("step {i}"),
                steps: Vec::new(),
                partial_reply: String::new(),
            }));
        }
        // Discrete transcript_append flushes active_turn and emits transcript_append immediately
        store.add_transcript("user", "Привет", None);

        let ev1 = format!("{:?}", out_rx.recv().await.unwrap().unwrap());
        let ev2 = format!("{:?}", out_rx.recv().await.unwrap().unwrap());
        assert!(ev1.contains("active_turn") && ev1.contains("step 4"));
        assert!(ev2.contains("transcript_append") && ev2.contains("user"));

        // 3. Lag (> 128 events without reading) triggers resync
        drop(out_rx);
        let rx2 = store.subscribe_activity();
        for i in 0..140 {
            store.add_transcript("user", format!("flood-{i}"), None);
        }
        let mut out_rx2 = spawn_activity_coalescer(
            rx2,
            store.activity_snapshot(None),
            Duration::from_millis(20),
        );
        let _snap = out_rx2.recv().await.unwrap().unwrap();
        let lag_ev = format!("{:?}", out_rx2.recv().await.unwrap().unwrap());
        assert!(lag_ev.contains("resync") && lag_ev.contains("lagged"));

        // 4. Dropping receiver exits idle coalescer task promptly without another broadcast
        let rx3 = store.subscribe_activity();
        let (mut out_rx3, handle) = spawn_activity_coalescer_with_handle(
            rx3,
            store.activity_snapshot(None),
            Duration::from_millis(50),
        );
        let _ = out_rx3.recv().await.unwrap().unwrap();
        drop(out_rx3);
        tokio::time::timeout(Duration::from_millis(200), handle)
            .await
            .expect("coalescer task should exit promptly when receiver drops")
            .expect("coalescer task should not panic");
    }

    struct MockRoomCorrectionBackend {
        mode: std::sync::Mutex<MockRcMode>,
    }

    enum MockRcMode {
        Ready { calibrated: bool, enabled: bool },
        Unreachable,
        Timeout,
        SlowCalibrate(Arc<tokio::sync::Notify>),
    }

    #[async_trait]
    impl crate::room_correction::RoomCorrectionBackend for MockRoomCorrectionBackend {
        async fn status(
            &self,
        ) -> Result<crate::room_correction::RoomCorrectionStatus, RoomCorrectionError> {
            let mode = self.mode.lock().unwrap();
            match &*mode {
                MockRcMode::Ready { calibrated, enabled } => {
                    Ok(crate::room_correction::RoomCorrectionStatus {
                        available: true,
                        calibrated: *calibrated,
                        enabled: *enabled,
                        calibrating: false,
                        calibrated_at: if *calibrated {
                            Some("2026-12-03T00:00:00Z".to_string())
                        } else {
                            None
                        },
                        preamp_db: if *calibrated { -3.25 } else { 0.0 },
                        bands: if *calibrated {
                            vec![crate::room_correction::RoomCorrectionBand {
                                index: 0,
                                filter_type: "peak".to_string(),
                                min_freq_hz: 60.0,
                                max_freq_hz: 95.89,
                                freq_hz: 77.95,
                                bandwidth_hz: 35.89,
                                q: 2.172,
                                raw_gain_db: -3.81,
                                gain_db: -3.81,
                            }]
                        } else {
                            vec![]
                        },
                        last_error: None,
                        loudness_leveling: 0,
                        camilladsp_state: Some("Running".to_string()),
                    })
                }
                MockRcMode::Unreachable => {
                    Err(RoomCorrectionError::Upstream("connection refused".to_string()))
                }
                MockRcMode::Timeout | MockRcMode::SlowCalibrate(_) => {
                    Ok(crate::room_correction::RoomCorrectionStatus::unavailable(false, None))
                }
            }
        }

        async fn toggle(
            &self,
            enabled: bool,
        ) -> Result<crate::room_correction::RoomCorrectionStatus, RoomCorrectionError> {
            {
                let mut mode = self.mode.lock().unwrap();
                match &mut *mode {
                    MockRcMode::Ready { calibrated, enabled: cur } => {
                        if !*calibrated {
                            return Err(RoomCorrectionError::NotCalibrated(
                                "device is not calibrated yet".to_string(),
                            ));
                        }
                        *cur = enabled;
                    }
                    MockRcMode::Unreachable => {
                        return Err(RoomCorrectionError::Upstream("connection refused".to_string()));
                    }
                    MockRcMode::Timeout => {
                        return Err(RoomCorrectionError::Timeout("timeout".to_string()));
                    }
                    MockRcMode::SlowCalibrate(_) => {
                        return Err(RoomCorrectionError::Conflict("calibrating".to_string()));
                    }
                }
            }
            self.status().await
        }

        async fn set_leveling(
            &self,
            leveling: u8,
        ) -> Result<crate::room_correction::RoomCorrectionStatus, RoomCorrectionError> {
            let mut st = self.status().await?;
            st.loudness_leveling = leveling;
            Ok(st)
        }

        async fn calibrate(
            &self,
        ) -> Result<crate::room_correction::RoomCorrectionStatus, RoomCorrectionError> {
            let notify_opt = {
                let mode = self.mode.lock().unwrap();
                match &*mode {
                    MockRcMode::Unreachable => {
                        return Err(RoomCorrectionError::Upstream("connection refused".to_string()));
                    }
                    MockRcMode::Timeout => {
                        return Err(RoomCorrectionError::Timeout("timed out".to_string()));
                    }
                    MockRcMode::SlowCalibrate(n) => Some(Arc::clone(n)),
                    MockRcMode::Ready { .. } => None,
                }
            };
            if let Some(n) = notify_opt {
                n.notified().await;
            }
            {
                let mut mode = self.mode.lock().unwrap();
                *mode = MockRcMode::Ready {
                    calibrated: true,
                    enabled: true,
                };
            }
            self.status().await
        }
    }

    fn test_admin_server(backend: Option<Arc<dyn crate::room_correction::RoomCorrectionBackend>>) -> EngramHttpServer {
        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("secret-token");
        let store = StateStore::new(false);
        let mut srv = EngramHttpServer::new(cfg, store);
        srv.set_room_correction_for_test(Arc::new(RoomCorrectionService::with_backend(backend)));
        srv
    }

    #[tokio::test]
    async fn loudness_leveling_api_and_ducking_bypass() {
        use axum::body::to_bytes;
        use tower::ServiceExt;

        struct TrackingLevelingBackend {
            leveling: std::sync::atomic::AtomicU8,
            duck_events: std::sync::Mutex<Vec<bool>>,
        }

        #[async_trait]
        impl crate::room_correction::RoomCorrectionBackend for TrackingLevelingBackend {
            async fn status(
                &self,
            ) -> Result<crate::room_correction::RoomCorrectionStatus, RoomCorrectionError> {
                Ok(crate::room_correction::RoomCorrectionStatus {
                    available: true,
                    calibrated: false,
                    enabled: false,
                    calibrating: false,
                    calibrated_at: None,
                    preamp_db: 0.0,
                    bands: vec![],
                    loudness_leveling: self.leveling.load(std::sync::atomic::Ordering::SeqCst),
                    last_error: None,
                    camilladsp_state: Some("Running".to_string()),
                })
            }

            async fn toggle(
                &self,
                _enabled: bool,
            ) -> Result<crate::room_correction::RoomCorrectionStatus, RoomCorrectionError> {
                Err(RoomCorrectionError::NotCalibrated("uncalibrated".into()))
            }

            async fn set_leveling(
                &self,
                leveling: u8,
            ) -> Result<crate::room_correction::RoomCorrectionStatus, RoomCorrectionError> {
                self.leveling
                    .store(leveling, std::sync::atomic::Ordering::SeqCst);
                self.status().await
            }

            async fn set_ducking_bypass(&self, active: bool) -> Result<(), RoomCorrectionError> {
                self.duck_events.lock().unwrap().push(active);
                Ok(())
            }

            async fn calibrate(
                &self,
            ) -> Result<crate::room_correction::RoomCorrectionStatus, RoomCorrectionError> {
                self.status().await
            }
        }

        let backend = Arc::new(TrackingLevelingBackend {
            leveling: std::sync::atomic::AtomicU8::new(0),
            duck_events: std::sync::Mutex::new(Vec::new()),
        });
        let svc = Arc::new(RoomCorrectionService::with_backend(Some(backend.clone())));
        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("secret-token");
        let mut srv = EngramHttpServer::new(cfg, StateStore::new(false));
        srv.set_room_correction_for_test(Arc::clone(&svc));
        let app = srv.build_admin_router();

        // 1. Ducking with leveling=0 must NOT send any bypass calls
        svc.notify_ducking(true);
        svc.notify_ducking(false);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(backend.duck_events.lock().unwrap().is_empty());

        // 2. Out-of-range leveling (>100) returns 400
        let bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/audio/leveling")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"leveling":150}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        // 3. Valid leveling works even when calibrated == false
        let ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/audio/leveling")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"leveling":65}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(ok.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["loudness_leveling"], 65);
        assert_eq!(body["calibrated"], false);
        assert_eq!(svc.cached_leveling(), 65);

        // 4. With leveling > 0, notify_ducking triggers bypass true -> false cleanly
        svc.notify_ducking(true);
        svc.notify_ducking(true); // deduplicated
        tokio::time::sleep(Duration::from_millis(25)).await;
        svc.notify_ducking(false);
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(*backend.duck_events.lock().unwrap(), vec![true, false]);
    }

    #[tokio::test]
    async fn room_correction_unconfigured_returns_safe_status_and_503_on_mutations() {
        use axum::body::to_bytes;
        use tower::ServiceExt;
        let srv = test_admin_server(None);
        let app = srv.build_admin_router();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/audio/room-correction")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["available"], false);
        assert_eq!(body["calibrated"], false);
        assert!(body["last_error"].is_null());

        for uri in ["/api/audio/room-correction/toggle", "/api/audio/room-correction/calibrate"] {
            let payload = if uri.ends_with("toggle") { r#"{"enabled":true}"# } else { "" };
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer secret-token")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(payload))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
    }

    #[tokio::test]
    async fn room_correction_toggle_and_calibrate_lifecycle_and_errors() {
        use axum::body::to_bytes;
        use tower::ServiceExt;
        let backend = Arc::new(MockRoomCorrectionBackend {
            mode: std::sync::Mutex::new(MockRcMode::Ready {
                calibrated: false,
                enabled: false,
            }),
        });
        let srv = test_admin_server(Some(backend.clone()));
        let app = srv.build_admin_router();

        // Toggle before calibration -> 400
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/audio/room-correction/toggle")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"enabled":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Calibrate -> 200
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/audio/room-correction/calibrate")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 8192).await.unwrap()).unwrap();
        assert_eq!(body["available"], true);
        assert_eq!(body["calibrated"], true);
        assert_eq!(body["enabled"], true);
        assert_eq!(body["preamp_db"], -3.25);

        // Toggle off -> 200
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/audio/room-correction/toggle")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"enabled":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 8192).await.unwrap()).unwrap();
        assert_eq!(body["enabled"], false);

        // Unreachable -> GET 200 with last_error, POST -> 502
        *backend.mode.lock().unwrap() = MockRcMode::Unreachable;
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/audio/room-correction")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["available"], false);
        assert!(body["last_error"].as_str().unwrap().contains("connection refused"));

        // Timeout -> 504
        *backend.mode.lock().unwrap() = MockRcMode::Timeout;
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/audio/room-correction/calibrate")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::GATEWAY_TIMEOUT);
    }

    #[tokio::test]
    async fn room_correction_concurrent_calibrate_returns_409_and_status_reports_calibrating() {
        use axum::body::to_bytes;
        use tower::ServiceExt;
        let notify = Arc::new(tokio::sync::Notify::new());
        let backend = Arc::new(MockRoomCorrectionBackend {
            mode: std::sync::Mutex::new(MockRcMode::SlowCalibrate(Arc::clone(&notify))),
        });
        let srv = test_admin_server(Some(backend));
        let app = srv.build_admin_router();

        let app1 = app.clone();
        let h1 = tokio::spawn(async move {
            app1.oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/audio/room-correction/calibrate")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        let st_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/audio/room-correction")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let st_body: Value =
            serde_json::from_slice(&to_bytes(st_resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(st_body["calibrating"], true);

        let dup_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/audio/room-correction/calibrate")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dup_resp.status(), StatusCode::CONFLICT);

        let tog_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/audio/room-correction/toggle")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"enabled":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tog_resp.status(), StatusCode::CONFLICT);

        notify.notify_one();
        let r1 = h1.await.unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn room_correction_transient_unreachable_clears_last_error_on_recovery() {
        use axum::body::to_bytes;
        use tower::ServiceExt;
        let backend = Arc::new(MockRoomCorrectionBackend {
            mode: std::sync::Mutex::new(MockRcMode::Unreachable),
        });
        let srv = test_admin_server(Some(backend.clone()));
        let app = srv.build_admin_router();

        let resp1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/audio/room-correction")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        let b1: Value =
            serde_json::from_slice(&to_bytes(resp1.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(b1["available"], false);
        assert!(b1["last_error"].as_str().unwrap().contains("connection refused"));

        // Recover backend -> next GET must return available=true and last_error=null
        *backend.mode.lock().unwrap() = MockRcMode::Ready {
            calibrated: true,
            enabled: true,
        };
        let resp2 = app
            .oneshot(
                Request::builder()
                    .uri("/api/audio/room-correction")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let b2: Value =
            serde_json::from_slice(&to_bytes(resp2.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(b2["available"], true);
        assert!(b2["last_error"].is_null());
    }

    #[tokio::test]
    async fn test_skills_crud_validation_and_opencode_reload_api() {
        use axum::body::to_bytes;
        use tower::ServiceExt;
        use crate::opencode::client::OpenCodeClient;
        use crate::dialogue::fsm::{DialogueFsm, StationBridge};
        use crate::ml_client::MockMlClient;
        use crate::skills::MAX_SKILL_FILE_BYTES;

        let tmp = tempfile::tempdir().unwrap();
        let skills_dir = tmp.path().join("skills");
        std::fs::create_dir_all(&skills_dir).unwrap();

        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("secret-token");
        cfg.opencode.skills_dir = skills_dir.clone();
        cfg.opencode.mock_mode = true;
        cfg.opencode.opencode_home = tmp.path().join("opencode");

        struct NoopStation;
        #[async_trait::async_trait]
        impl StationBridge for NoopStation {
            async fn send_run_start(&self) {}
            async fn send_stt_end(&self, _text: &str) {}
            async fn send_run_end(&self) {}
            async fn announce(
                &self,
                _media_url: &str,
                _text: &str,
                _start_conversation: bool,
                _timeout: std::time::Duration,
            ) -> bool {
                true
            }
        }

        let state = StateStore::new(false);
        let srv = EngramHttpServer::new(cfg.clone(), state.clone());

        let opencode = OpenCodeClient::new(cfg.opencode.clone(), Some(state.clone()), None);
        opencode.start().await.unwrap();
        let ml: Arc<dyn crate::ml_client::MlBackend> =
            Arc::new(MockMlClient::from_voice_config(&cfg.voice));
        let station: Arc<dyn StationBridge> = Arc::new(NoopStation);
        let fsm = DialogueFsm::new(
            cfg.dialogue.clone(),
            state.clone(),
            ml,
            Arc::clone(&opencode),
            station,
            srv.clips(),
            None,
            None,
            None,
            true,
        )
        .await;
        fsm.configure_skills_dir(skills_dir.clone());
        srv.set_dialogue_fsm(Arc::clone(&fsm)).await;
        srv.set_opencode_client(Arc::clone(&opencode)).await;

        let app = srv.build_admin_router();

        // 1. GET /api/skills when MAIN.md is missing -> using_fallback: true
        let list_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/skills")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_json: Value =
            serde_json::from_slice(&to_bytes(list_resp.into_body(), 16384).await.unwrap()).unwrap();
        assert_eq!(list_json["main_skill"]["exists"], false);
        assert_eq!(list_json["main_skill"]["using_fallback"], true);

        // 2. POST /api/skills/create -> invalid slug -> 400
        let bad_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/skills/create")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"slug":"Bad_Slug"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_create.status(), StatusCode::BAD_REQUEST);

        // 3. POST /api/skills/create -> valid -> 201, duplicate -> 409
        let ok_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/skills/create")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"slug":"home-lights","name":"home-lights","description":"Control lights"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_create.status(), StatusCode::CREATED);
        let created_json: Value =
            serde_json::from_slice(&to_bytes(ok_create.into_body(), 8192).await.unwrap()).unwrap();
        assert_eq!(created_json["skill"]["slug"], "home-lights");
        assert_eq!(created_json["skill"]["frontmatter_valid"], true);
        assert_eq!(created_json["reload_recommended"], true);

        let dup_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/skills/create")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"slug":"home-lights"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dup_create.status(), StatusCode::CONFLICT);

        // 4. PUT /api/skills/file > 256 KB -> 413
        let oversized = "a".repeat(MAX_SKILL_FILE_BYTES + 1);
        let put_oversized = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/skills/file")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_string(&json!({
                            "path": "MAIN.md",
                            "content": oversized
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // 5. PUT /api/skills/file for MAIN.md -> parses links
        let put_main = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/skills/file")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_string(&json!({
                            "path": "MAIN.md",
                            "content": "Use [home-lights](./home-lights/SKILL.md) and $missing-one."
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_main.status(), StatusCode::OK);
        let put_main_json: Value =
            serde_json::from_slice(&to_bytes(put_main.into_body(), 8192).await.unwrap()).unwrap();
        assert_eq!(put_main_json["links"].as_array().unwrap().len(), 2);

        // 6. DELETE /api/skills/file?path=MAIN.md -> 403 Forbidden
        let del_main = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/skills/file?path=MAIN.md")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_main.status(), StatusCode::FORBIDDEN);

        // 7. GET /api/opencode/reload-status -> reload_recommended: true
        let status_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/opencode/reload-status")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(status_resp.status(), StatusCode::OK);
        let status_json: Value =
            serde_json::from_slice(&to_bytes(status_resp.into_body(), 4096).await.unwrap())
                .unwrap();
        assert_eq!(status_json["reload_recommended"], true);
        assert_eq!(status_json["is_busy"], false);

        // 7b. GET /api/opencode/status -> exposes OpenCode metadata expected by Web UI
        let oc_status_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/opencode/status")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(oc_status_resp.status(), StatusCode::OK);
        let oc_status_json: Value =
            serde_json::from_slice(&to_bytes(oc_status_resp.into_body(), 4096).await.unwrap())
                .unwrap();
        assert_eq!(oc_status_json["ok"], true);
        assert_eq!(oc_status_json["connected"], true);
        assert_eq!(oc_status_json["provider"], cfg.opencode.provider);
        assert_eq!(oc_status_json["working_model"], cfg.opencode.working_model);
        assert_eq!(oc_status_json["realtime_model"], cfg.voice.realtime_model);

        // 8. POST /api/opencode/reload -> ok: true, clears reload_recommended
        let reload_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/opencode/reload")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reload_resp.status(), StatusCode::OK);
        let reload_json: Value =
            serde_json::from_slice(&to_bytes(reload_resp.into_body(), 8192).await.unwrap())
                .unwrap();
        assert_eq!(reload_json["ok"], true);
        assert_eq!(reload_json["thread_reset"], true);
        assert_eq!(reload_json["realtime_reset"], true);
        assert!(!reload_json["warnings"].as_array().unwrap().is_empty());

        // 9. DELETE /api/skills/file?path=home-lights/SKILL.md -> 200 and cleans empty dir
        let del_skill = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/skills/file?path=home-lights/SKILL.md")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_skill.status(), StatusCode::OK);
        assert!(!skills_dir.join("home-lights").exists());
    }

    #[tokio::test]
    async fn test_opencode_reload_fails_when_skills_list_verification_fails() {
        use axum::body::to_bytes;
        use tower::ServiceExt;
        use crate::opencode::client::{
            ApprovalDecision, OpenCodeBackend, OpenCodeClient, OpenCodeServerInfo,
            OpenCodeSseEvent, PromptOptions,
        };

        struct FailingSkillsListBackend;
        #[async_trait::async_trait]
        impl OpenCodeBackend for FailingSkillsListBackend {
            async fn start(&self) -> anyhow::Result<OpenCodeServerInfo> {
                self.info().await
            }
            async fn stop(&self) -> anyhow::Result<()> {
                Ok(())
            }
            async fn info(&self) -> anyhow::Result<OpenCodeServerInfo> {
                Ok(OpenCodeServerInfo {
                    version: Some("mock-v2".to_string()),
                    directory: None,
                    raw: json!({}),
                })
            }
            async fn create_session(
                &self,
                _title: Option<&str>,
                _cwd: Option<&str>,
                _system: Option<&str>,
                _agent: Option<&str>,
            ) -> anyhow::Result<String> {
                Ok("ses_fail_skills".to_string())
            }
            async fn get_session(&self, session_id: &str) -> anyhow::Result<Value> {
                Ok(json!({ "id": session_id }))
            }
            async fn delete_session(&self, _session_id: &str) -> anyhow::Result<()> {
                Ok(())
            }
            async fn list_messages(&self, _session_id: &str) -> anyhow::Result<Vec<Value>> {
                Ok(Vec::new())
            }
            async fn prompt(
                &self,
                _session_id: &str,
                _text: &str,
                _opts: PromptOptions,
            ) -> anyhow::Result<String> {
                Ok("turn_1".to_string())
            }
            async fn interrupt(&self, _session_id: &str) -> anyhow::Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn compact(&self, _session_id: &str) -> anyhow::Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn reply_permission(
                &self,
                _session_id: &str,
                _request_id: &str,
                _decision: &ApprovalDecision,
            ) -> anyhow::Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn reply_form(
                &self,
                _session_id: &str,
                _request_id: &str,
                _answers: &HashMap<String, Vec<String>>,
            ) -> anyhow::Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_skills(&self) -> anyhow::Result<Value> {
                anyhow::bail!("skills/list failed")
            }
            async fn subscribe_events(
                &self,
            ) -> anyhow::Result<tokio::sync::mpsc::UnboundedReceiver<OpenCodeSseEvent>> {
                let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
                Ok(rx)
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("secret-token");
        cfg.opencode.skills_dir = tmp.path().join("skills");
        cfg.opencode.opencode_home = tmp.path().join("opencode");
        std::fs::create_dir_all(&cfg.opencode.skills_dir).unwrap();

        let state = StateStore::new(false);
        let srv = EngramHttpServer::new(cfg.clone(), state.clone());
        let backend: Arc<dyn OpenCodeBackend> = Arc::new(FailingSkillsListBackend);
        let opencode = OpenCodeClient::new(cfg.opencode.clone(), Some(state), Some(backend));
        opencode.start().await.unwrap();
        srv.set_opencode_client(opencode).await;

        let app = srv.build_admin_router();
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/opencode/reload")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 8192).await.unwrap()).unwrap();
        assert_eq!(body["ok"], false);
        assert_eq!(body["skills_verified"], false);
        assert!(body["error"]
            .as_str()
            .unwrap()
            .contains("skills_list_verification_failed"));
    }

    #[tokio::test]
    async fn test_internal_media_ducking_clear_preserves_cast_browser_bridge_ducking() {
        use axum::{extract::State as AxumState, routing::post, Json as AxumJson, Router};
        use tokio::net::TcpListener;
        use tower::ServiceExt;

        let ducks = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
        let bridge_app = Router::new()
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
        let bridge_srv = tokio::spawn(async move {
            let _ = axum::serve(listener, bridge_app).await;
        });

        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("secret-token");
        cfg.media.browser_bridge_url = format!("http://{addr}");

        let mc = Arc::new(MediaClient::new(&cfg.media).unwrap());
        let srv = EngramHttpServer::new(cfg, StateStore::new(false));
        srv.set_media_client(Arc::clone(&mc)).await;

        // Cast TV is ducked (BrowserBridge) and paused_by_station is set
        mc.set_ducking(true).await;
        mc.set_paused_by_station(true);
        assert!(mc.is_ducking_active());
        assert!(mc.is_paused_by_station());

        // POST /internal/media/ducking/clear clears paused_by_station but preserves BrowserBridge ducking
        let resp = srv
            .build_admin_router()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/internal/media/ducking/clear")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!mc.is_paused_by_station());
        assert!(
            mc.is_ducking_active(),
            "handle_clear_media_ducking must preserve active BrowserBridge ducking"
        );

        // Subsequent set_ducking(false) still restores Cast TV via POST /session/duck { active: false }
        mc.set_ducking(false).await;
        assert!(!mc.is_ducking_active());
        let calls = ducks.lock().await;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["active"], json!(true));
        assert_eq!(calls[1]["active"], json!(false));

        bridge_srv.abort();
    }

    #[tokio::test]
    async fn api_logs_enforces_auth_and_filters_entries() {
        use tower::ServiceExt;

        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("logs-secret");
        let buf = LogBuffer::new(32);
        buf.push("INFO", "engram_core::fsm", "core", "wake word".into());
        buf.push("WARN", "engram_core::media", "core", "ducking retry".into());
        buf.push("ERROR", "engram_core::opencode", "core", "sse disconnect".into());

        let srv = EngramHttpServer::with_log_buffer(cfg, StateStore::new(false), buf);

        // Unauthorized without token
        let unauth = srv
            .build_admin_router()
            .oneshot(
                Request::builder()
                    .uri("/api/logs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Authorized with level filter
        let ok = srv
            .build_admin_router()
            .oneshot(
                Request::builder()
                    .uri("/api/logs?level=warn")
                    .header(header::AUTHORIZATION, "Bearer logs-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(ok.into_body(), 1024 * 64).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["total_buffered"], json!(3));
        assert_eq!(body["entries"].as_array().unwrap().len(), 2);
        assert_eq!(body["entries"][0]["level"], json!("WARN"));
        assert_eq!(body["entries"][1]["level"], json!("ERROR"));

        // Demo mode returns sample entries
        let demo = srv
            .build_admin_router()
            .oneshot(
                Request::builder()
                    .uri("/api/logs?demo=degraded&level=error")
                    .header(header::AUTHORIZATION, "Bearer logs-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(demo.status(), StatusCode::OK);
        let demo_bytes = axum::body::to_bytes(demo.into_body(), 1024 * 64).await.unwrap();
        let demo_body: Value = serde_json::from_slice(&demo_bytes).unwrap();
        assert!(!demo_body["entries"].as_array().unwrap().is_empty());
        assert_eq!(demo_body["entries"][0]["level"], json!("ERROR"));
    }

    #[tokio::test]
    async fn api_logs_stream_emits_snapshot_and_live_entries() {
        use tower::ServiceExt;

        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("stream-secret");
        let buf = LogBuffer::new(32);
        buf.push("INFO", "engram_core", "core", "startup ok".into());

        let srv = EngramHttpServer::with_log_buffer(cfg, StateStore::new(false), buf.clone());
        let resp = srv
            .build_admin_router()
            .oneshot(
                Request::builder()
                    .uri("/api/logs/stream")
                    .header(header::AUTHORIZATION, "Bearer stream-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let mut body_stream = resp.into_body().into_data_stream();
        let first_chunk = tokio::time::timeout(Duration::from_secs(2), body_stream.next())
            .await
            .expect("snapshot chunk timeout")
            .expect("snapshot chunk present")
            .expect("snapshot bytes ok");
        let first_text = String::from_utf8_lossy(&first_chunk);
        assert!(first_text.contains("event: snapshot"));
        assert!(first_text.contains("startup ok"));

        buf.push("WARN", "engram_core::fsm", "core", "live warning".into());
        let second_chunk = tokio::time::timeout(Duration::from_secs(2), body_stream.next())
            .await
            .expect("live chunk timeout")
            .expect("live chunk present")
            .expect("live bytes ok");
        let second_text = String::from_utf8_lossy(&second_chunk);
        assert!(second_text.contains("event: log"));
        assert!(second_text.contains("live warning"));
    }

    #[tokio::test]
    async fn bark_reverse_proxy_supports_subpath_and_host_routing() {
        use tower::ServiceExt;

        let mock_bark = Router::new().fallback(any(|req: Request| async move {
            let method = req.method().as_str().to_string();
            let path = req.uri().path().to_string();
            let query = req.uri().query().unwrap_or("").to_string();
            let forwarded_host = req
                .headers()
                .get("x-forwarded-host")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body = axum::body::to_bytes(req.into_body(), 1024 * 64)
                .await
                .unwrap_or_default();
            let body_str = String::from_utf8_lossy(&body).to_string();
            (
                StatusCode::OK,
                Json(json!({
                    "code": 200,
                    "method": method,
                    "path": path,
                    "query": query,
                    "forwarded_host": forwarded_host,
                    "body": body_str,
                })),
            )
        }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bark_port = listener.local_addr().unwrap().port();
        let bark_task = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_bark).await;
        });

        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("admin-secret");
        cfg.bark.server_url = format!("http://127.0.0.1:{bark_port}");
        cfg.bark.public_hosts = vec!["bark.engram.lan".to_string()];

        let srv = EngramHttpServer::new(cfg, StateStore::new(false));
        let app = srv.build_admin_router();

        // 1. Subpath /bark/ping works without admin Bearer token
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/bark/ping")
                    .header(header::HOST, "engram.lan")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 1024 * 64).await.unwrap())
                .unwrap();
        assert_eq!(body["path"], json!("/ping"));
        assert_eq!(body["forwarded_host"], json!("engram.lan"));

        // 2. Subpath preserves percent-encoding and query string
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/bark/mykey/%D0%9F%D1%80%D0%B8%D0%B2%D0%B5%D1%82?group=ENGRAM")
                    .header(header::HOST, "engram.lan")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 1024 * 64).await.unwrap())
                .unwrap();
        assert_eq!(body["path"], json!("/mykey/%D0%9F%D1%80%D0%B8%D0%B2%D0%B5%D1%82"));
        assert_eq!(body["query"], json!("group=ENGRAM"));

        // 3. Subpath root /bark -> / and POST /bark/push forwards JSON body
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/bark/push")
                    .header(header::HOST, "engram.lan")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"body":"hello"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 1024 * 64).await.unwrap())
                .unwrap();
        assert_eq!(body["method"], json!("POST"));
        assert_eq!(body["path"], json!("/push"));
        assert_eq!(body["body"], json!(r#"{"body":"hello"}"#));

        // 4. Separate Host domain (BARK_PUBLIC_HOST) routes both matched (/) and unmatched (/ping) paths to Bark
        for (host_hdr, uri, expected_path) in [
            ("bark.engram.lan", "/", "/"),
            ("bark.engram.lan:18099", "/ping", "/ping"),
            ("BARK.ENGRAM.LAN", "/register?device_token=abc", "/register"),
            ("bark.engram.lan", "/api/status", "/api/status"),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::HOST, host_hdr)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "uri={uri}");
            let body: Value = serde_json::from_slice(
                &axum::body::to_bytes(resp.into_body(), 1024 * 64).await.unwrap(),
            )
            .unwrap();
            assert_eq!(body["path"], json!(expected_path));
        }

        // 5. Main domain still serves dashboard HTML and protects admin API
        let dash = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(header::HOST, "engram.lan")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dash.status(), StatusCode::OK);
        assert!(dash
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .contains("text/html"));

        let unauth_api = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/notify/send")
                    .header(header::HOST, "engram.lan")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_api.status(), StatusCode::UNAUTHORIZED);

        // 6. Loop protection prevents proxy cycles
        let loop_resp = app
            .oneshot(
                Request::builder()
                    .uri("/bark/ping")
                    .header(BARK_PROXY_LOOP_HEADER, "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(loop_resp.status(), StatusCode::LOOP_DETECTED);

        bark_task.abort();
    }

    #[test]
    fn web_voice_clip_wav_header_and_reuse() {
        let pcm = vec![0u8, 1, 2, 3, 4, 5, 6, 7];
        let wav = build_wav_from_pcm16(&pcm, 24000);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 24000);
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 8);
        assert_eq!(&wav[44..], &pcm[..]);

        let reg = TtsClipRegistry::new(Arc::new(|id| format!("/tts/{id}.wav")), 30.0);
        let clip_id = reg.register_web_wav(wav.clone());
        // Reusable across multiple reads (supports "Replay" in Web UI)
        assert_eq!(reg.get_web_wav(&clip_id).unwrap().as_ref(), wav.as_slice());
        assert_eq!(reg.get_web_wav(&clip_id).unwrap().as_ref(), wav.as_slice());
    }

    #[tokio::test]
    async fn messengers_routes_auth_demo_and_crud() {
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::default();
        cfg.server.admin_token =
            crate::config::SecretString::new("msg-admin-tok", "admin_token");
        cfg.media.browser_cast_file = dir.path().join("browser_cast.json");
        let app = EngramHttpServer::new(cfg, StateStore::new(false)).build_admin_router();

        let send = |method: Method, uri: &str, body: Option<Value>, auth: bool| {
            let app = app.clone();
            let uri = uri.to_string();
            async move {
                let mut builder = Request::builder().method(method).uri(uri);
                if auth {
                    builder = builder.header(header::AUTHORIZATION, "Bearer msg-admin-tok");
                }
                let req = match body {
                    Some(val) => builder
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(val.to_string()))
                        .unwrap(),
                    None => builder.body(Body::empty()).unwrap(),
                };
                app.oneshot(req).await.unwrap()
            }
        };

        // Unauthenticated requests are rejected.
        assert_eq!(
            send(Method::GET, "/api/messengers", None, false).await.status(),
            StatusCode::UNAUTHORIZED
        );

        // Demo mode returns empty list on GET and blocks mutations.
        let demo_get = send(Method::GET, "/api/messengers?demo=degraded", None, true).await;
        assert_eq!(demo_get.status(), StatusCode::OK);
        let demo_post = send(
            Method::POST,
            "/api/messengers?demo=degraded",
            Some(json!({ "name": "Telegram", "url": "https://web.telegram.org" })),
            true,
        )
        .await;
        assert_eq!(demo_post.status(), StatusCode::CONFLICT);

        // Create, reject duplicate, update, list, delete.
        let created_resp = send(
            Method::POST,
            "/api/messengers",
            Some(json!({ "name": "Telegram", "url": "web.telegram.org", "note": "main" })),
            true,
        )
        .await;
        assert_eq!(created_resp.status(), StatusCode::CREATED);
        let created_bytes = axum::body::to_bytes(created_resp.into_body(), 16_384)
            .await
            .unwrap();
        let created_json: Value = serde_json::from_slice(&created_bytes).unwrap();
        let id = created_json["entry"]["id"].as_str().unwrap().to_string();
        assert_eq!(created_json["entry"]["url"], "https://web.telegram.org");

        let dup = send(
            Method::POST,
            "/api/messengers",
            Some(json!({ "name": "TG", "url": "https://WEB.TELEGRAM.ORG/" })),
            true,
        )
        .await;
        assert_eq!(dup.status(), StatusCode::CONFLICT);

        let invalid = send(
            Method::POST,
            "/api/messengers",
            Some(json!({ "name": "Bad", "url": "javascript:alert(1)" })),
            true,
        )
        .await;
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

        let updated = send(
            Method::PUT,
            &format!("/api/messengers/{id}"),
            Some(json!({ "name": "Telegram A", "url": "https://web.telegram.org/a/", "note": "work" })),
            true,
        )
        .await;
        assert_eq!(updated.status(), StatusCode::OK);

        let listed = send(Method::GET, "/api/messengers", None, true).await;
        assert_eq!(listed.status(), StatusCode::OK);
        let listed_bytes = axum::body::to_bytes(listed.into_body(), 16_384)
            .await
            .unwrap();
        let listed_json: Value = serde_json::from_slice(&listed_bytes).unwrap();
        assert_eq!(listed_json["entries"].as_array().unwrap().len(), 1);
        assert_eq!(listed_json["entries"][0]["name"], "Telegram A");

        let deleted = send(Method::DELETE, &format!("/api/messengers/{id}"), None, true).await;
        assert_eq!(deleted.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn threads_history_search_reset_and_status_telemetry_routes() {
        use crate::db::{
            ConversationDb, NewMessage, NewThread, NewToolCallStart, ThreadCounterBump,
            ToolCallFinish,
        };
        use axum::body::to_bytes;
        use tower::ServiceExt;

        struct NoopStation;
        #[async_trait]
        impl crate::dialogue::fsm::StationBridge for NoopStation {
            async fn send_run_start(&self) {}
            async fn send_stt_end(&self, _text: &str) {}
            async fn send_run_end(&self) {}
            async fn announce(
                &self,
                _media_url: &str,
                _text: &str,
                _start_conv: bool,
                _t: Duration,
            ) -> bool {
                true
            }
        }

        let tmp = tempfile::TempDir::new().unwrap();
        let db = Arc::new(ConversationDb::open(tmp.path().join("engram.db")).unwrap());

        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("thr-secret");
        let store = StateStore::new(false);
        let srv = EngramHttpServer::new(cfg.clone(), store.clone());

        // Without FSM/DB configured, threads endpoints return 503 (and enforce auth).
        let unauth_router = srv.build_admin_router();
        let unauth = unauth_router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/threads")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let no_db = unauth_router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/threads")
                    .header(header::AUTHORIZATION, "Bearer thr-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(no_db.status(), StatusCode::SERVICE_UNAVAILABLE);

        // Seed 2 threads (1 closed, 1 active) with messages + tool call.
        let now_ms = chrono::Utc::now().timestamp_millis();
        let closed_thr = db.create_thread(NewThread::new(now_ms - 120_000)).await.unwrap();
        let seq_c1 = db
            .insert_message(
                NewMessage {
                    id: "m-closed-1".into(),
                    thread_id: closed_thr.id.clone(),
                    turn_id: Some("turn-c1".into()),
                    role: "user".into(),
                    kind: Some("message".into()),
                    channel: Some("voice_local".into()),
                    content: "Подскажи рецепт борща".into(),
                    reasoning_summary: None,
                    choices_json: None,
                    task_ref_json: None,
                    interrupted: false,
                    latency_json: None,
                    created_at_ms: now_ms - 110_000,
                    consolidate_eligible: true,
                },
                Some(ThreadCounterBump {
                    dialogue_turns_delta: 1,
                    turns_since_compact_delta: 1,
                    transcript_chars_delta: 40,
                    last_user_turn_at_ms: Some(now_ms - 110_000),
                    fallback_title: Some("Рецепт борща".into()),
                }),
            )
            .await
            .unwrap();
        db.mark_messages_consolidated(&[seq_c1], now_ms - 90_000, &closed_thr.id, Some("Обсудили борщ"))
            .await
            .unwrap();
        db.close_thread(&closed_thr.id, "idle_accumulated", None, now_ms - 80_000)
            .await
            .unwrap();

        let active_thr = db.create_thread(NewThread::new(now_ms - 60_000)).await.unwrap();
        let seq_a1 = db
            .insert_message(
                NewMessage {
                    id: "m-act-1".into(),
                    thread_id: active_thr.id.clone(),
                    turn_id: Some("turn-a1".into()),
                    role: "user".into(),
                    kind: Some("message".into()),
                    channel: Some("web_text".into()),
                    content: "Включи утренний джаз".into(),
                    reasoning_summary: None,
                    choices_json: None,
                    task_ref_json: None,
                    interrupted: false,
                    latency_json: None,
                    created_at_ms: now_ms - 30_000,
                    consolidate_eligible: true,
                },
                Some(ThreadCounterBump {
                    dialogue_turns_delta: 1,
                    turns_since_compact_delta: 1,
                    transcript_chars_delta: 120,
                    last_user_turn_at_ms: Some(now_ms - 30_000),
                    fallback_title: Some("Утренний джаз".into()),
                }),
            )
            .await
            .unwrap();
        db.upsert_tool_call_start(NewToolCallStart {
            thread_id: active_thr.id.clone(),
            turn_id: Some("turn-a1".into()),
            message_seq: None,
            call_id: Some("call-jazz-1".into()),
            kind: Some("tool".into()),
            name: "media_search_and_play".into(),
            args_json: Some(r#"{"query":"morning jazz"}"#.into()),
            status: "running".into(),
            started_at_ms: now_ms - 29_500,
        })
        .await
        .unwrap();
        db.finish_tool_call(ToolCallFinish {
            thread_id: active_thr.id.clone(),
            turn_id: Some("turn-a1".into()),
            call_id: Some("call-jazz-1".into()),
            name: None,
            args_json: None,
            result_preview: Some(r#"{"playing":"Miles Davis"}"#.into()),
            status: "completed".into(),
            finished_at_ms: now_ms - 29_200,
            duration_ms: Some(300),
        })
        .await
        .unwrap();
        let seq_a2 = db
            .insert_message(
                NewMessage {
                    id: "m-act-2".into(),
                    thread_id: active_thr.id.clone(),
                    turn_id: Some("turn-a1".into()),
                    role: "assistant".into(),
                    kind: Some("message".into()),
                    channel: Some("web_text".into()),
                    content: "Включил утренний джаз на Станции.".into(),
                    reasoning_summary: Some("Запускаю музыку через Music Assistant.".into()),
                    choices_json: None,
                    task_ref_json: None,
                    interrupted: false,
                    latency_json: None,
                    created_at_ms: now_ms - 29_000,
                    consolidate_eligible: true,
                },
                None,
            )
            .await
            .unwrap();
        db.attach_turn_tool_calls_to_message(&active_thr.id, "turn-a1", seq_a2)
            .await
            .unwrap();
        db.update_thread_input_tokens(&active_thr.id, 12_500).await.unwrap();

        let ml: Arc<dyn crate::ml_client::MlBackend> =
            Arc::new(crate::ml_client::MockMlClient::from_voice_config(&cfg.voice));
        let mut oc_cfg = cfg.opencode.clone();
        oc_cfg.mock_mode = true;
        let opencode = OpenCodeClient::new(oc_cfg, Some(store.clone()), None);
        opencode.start().await.unwrap();
        let fsm = crate::dialogue::fsm::DialogueFsm::new(
            cfg.dialogue.clone(),
            store.clone(),
            ml,
            Arc::clone(&opencode),
            Arc::new(NoopStation),
            srv.clips(),
            None,
            None,
            None,
            true,
        )
        .await;
        fsm.configure_db(Arc::clone(&db)).await;
        srv.set_dialogue_fsm(Arc::clone(&fsm)).await;

        let router = srv.build_admin_router();
        let send = |method: Method, uri: &str, body: Option<Value>| {
            let r = router.clone();
            let uri = uri.to_string();
            async move {
                let mut req = Request::builder()
                    .method(method)
                    .uri(&uri)
                    .header(header::AUTHORIZATION, "Bearer thr-secret");
                let body = if let Some(v) = body {
                    req = req.header(header::CONTENT_TYPE, "application/json");
                    Body::from(v.to_string())
                } else {
                    Body::empty()
                };
                r.oneshot(req.body(body).unwrap()).await.unwrap()
            }
        };

        // 1. Enriched /api/status telemetry
        let status_resp = send(Method::GET, "/api/status", None).await;
        assert_eq!(status_resp.status(), StatusCode::OK);
        let status_json: Value =
            serde_json::from_slice(&to_bytes(status_resp.into_body(), 65_536).await.unwrap())
                .unwrap();
        assert_eq!(status_json["dialogue"]["voice_thread_id"], active_thr.id);
        assert_eq!(status_json["dialogue"]["thread_turns"], 1);
        assert_eq!(status_json["dialogue"]["thread_effective_tokens"], 12_500);
        assert!(status_json["dialogue"]["thread_idle_sec"].as_f64().is_some());
        assert_eq!(status_json["dialogue"]["pending_memory_turns"], 1);
        assert_eq!(status_json["dialogue"]["consolidating"], false);
        assert_eq!(status_json["dialogue"]["last_consolidated_at_ms"], now_ms - 90_000);

        // 2. Paginated GET /api/threads?limit=1&offset=0
        let list_resp = send(Method::GET, "/api/threads?limit=1&offset=0", None).await;
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_json: Value =
            serde_json::from_slice(&to_bytes(list_resp.into_body(), 65_536).await.unwrap())
                .unwrap();
        assert_eq!(list_json["ok"], true);
        assert_eq!(list_json["active_thread_id"], active_thr.id);
        assert_eq!(list_json["has_more"], true);
        assert_eq!(list_json["threads"].as_array().unwrap().len(), 1);
        assert_eq!(list_json["threads"][0]["id"], active_thr.id);

        // 3. GET /api/threads/{id}/messages with cursor pagination + joined tool_calls
        let msg_resp = send(
            Method::GET,
            &format!("/api/threads/{}/messages?limit=1", active_thr.id),
            None,
        )
        .await;
        assert_eq!(msg_resp.status(), StatusCode::OK);
        let msg_json: Value =
            serde_json::from_slice(&to_bytes(msg_resp.into_body(), 65_536).await.unwrap())
                .unwrap();
        assert_eq!(msg_json["has_more"], true);
        assert_eq!(msg_json["next_before_seq"], seq_a2);
        assert_eq!(msg_json["messages"].as_array().unwrap().len(), 1);
        assert_eq!(msg_json["messages"][0]["id"], "m-act-2");
        assert_eq!(msg_json["messages"][0]["tool_calls"][0]["name"], "media_search_and_play");
        assert_eq!(
            msg_json["messages"][0]["tool_calls"][0]["args_json"],
            r#"{"query":"morning jazz"}"#
        );
        assert_eq!(
            msg_json["messages"][0]["tool_calls"][0]["result_preview"],
            r#"{"playing":"Miles Davis"}"#
        );
        assert_eq!(msg_json["messages"][0]["tool_calls"][0]["duration_ms"], 300);

        let older_resp = send(
            Method::GET,
            &format!(
                "/api/threads/{}/messages?before_seq={}&limit=10",
                active_thr.id, seq_a2
            ),
            None,
        )
        .await;
        assert_eq!(older_resp.status(), StatusCode::OK);
        let older_json: Value =
            serde_json::from_slice(&to_bytes(older_resp.into_body(), 65_536).await.unwrap())
                .unwrap();
        assert_eq!(older_json["has_more"], false);
        assert_eq!(older_json["messages"].as_array().unwrap().len(), 1);
        assert_eq!(older_json["messages"][0]["seq"], seq_a1);

        // 404 for unknown thread and 400 for invalid before_seq
        let not_found = send(Method::GET, "/api/threads/thr_missing/messages", None).await;
        assert_eq!(not_found.status(), StatusCode::NOT_FOUND);
        let bad_seq = send(
            Method::GET,
            &format!("/api/threads/{}/messages?before_seq=0", active_thr.id),
            None,
        )
        .await;
        assert_eq!(bad_seq.status(), StatusCode::BAD_REQUEST);

        // 4. GET /api/threads/search (no collision with /api/threads/{id}/messages + 400 on empty)
        let empty_q = send(Method::GET, "/api/threads/search?q=%20%20", None).await;
        assert_eq!(empty_q.status(), StatusCode::BAD_REQUEST);

        let search_resp = send(
            Method::GET,
            "/api/threads/search?q=%D0%B1%D0%BE%D1%80%D1%89%D0%B0&limit=10",
            None,
        )
        .await;
        assert_eq!(search_resp.status(), StatusCode::OK);
        let search_json: Value =
            serde_json::from_slice(&to_bytes(search_resp.into_body(), 65_536).await.unwrap())
                .unwrap();
        assert_eq!(search_json["ok"], true);
        let hits = search_json["results"].as_array().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["thread_id"], closed_thr.id);
        assert_eq!(hits[0]["thread_title"], "Рецепт борща");

        // 5. POST /api/dialogue/reset creates fresh active thread & closes previous one
        let reset_resp = send(
            Method::POST,
            "/api/dialogue/reset",
            Some(json!({ "clear_handoff": true })),
        )
        .await;
        assert_eq!(reset_resp.status(), StatusCode::OK);
        let reset_json: Value =
            serde_json::from_slice(&to_bytes(reset_resp.into_body(), 65_536).await.unwrap())
                .unwrap();
        let new_tid = reset_json["thread_id"].as_str().unwrap();
        assert_ne!(new_tid, active_thr.id);
        let old_after = db.get_thread(&active_thr.id).await.unwrap().unwrap();
        assert_eq!(old_after.status, "closed");
        assert_eq!(old_after.close_reason.as_deref(), Some("manual_web_reset"));

        opencode.stop().await;
    }

    #[tokio::test]
    async fn test_numeric_runtime_settings_validation_persistence_and_live_application() {
        use axum::body::to_bytes;
        use tower::ServiceExt;
        use crate::config::{
            load_dialogue_settings, load_media_playback_settings, load_opencode_settings,
            DialogueRuntimeSettings, MediaPlaybackSettings, OpenCodeRuntimeSettings,
        };
        use crate::dialogue::notifications::GentleNotificationQueue;

        let dir = tempfile::tempdir().unwrap();
        let dlg_path = dir.path().join("dialogue_settings.json");
        let media_path = dir.path().join("media_settings.json");
        let oc_path = dir.path().join("opencode_settings.json");

        // Backward compatibility: legacy JSON files missing new keys inherit engram.yaml defaults.
        std::fs::write(&dlg_path, r#"{"mode":"question_only","follow_up_base_sec":5.0}"#).unwrap();
        std::fs::write(&media_path, r#"{"mode":"browser","browser_music_service":"auto"}"#).unwrap();

        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("tok");
        cfg.dialogue.dialogue_settings_file = dlg_path.clone();
        cfg.dialogue.approval_timeout_sec = 22.0;
        cfg.dialogue.notify_idle_silence_sec = 2.5;
        cfg.dialogue.notify_coalesce_window_sec = 18.0;
        cfg.media.media_settings_file = media_path.clone();
        cfg.media.duck_volume_level = 35;
        cfg.media.radio_fixed_gain_db = -5.5;
        cfg.opencode.settings_file = oc_path.clone();
        cfg.opencode.tool_progress_feedback_sec = 4.5;
        cfg.opencode.mock_mode = true;

        let loaded_dlg = load_dialogue_settings(
            &dlg_path,
            DialogueRuntimeSettings::from_dialogue_config(&cfg.dialogue),
        );
        assert_eq!(loaded_dlg.mode, crate::dialogue::policy::DialogueMode::QuestionOnly);
        assert!((loaded_dlg.approval_timeout_sec - 22.0).abs() < 1e-6);
        assert!((loaded_dlg.notify_idle_silence_sec - 2.5).abs() < 1e-6);
        assert!((loaded_dlg.notify_coalesce_window_sec - 18.0).abs() < 1e-6);

        let loaded_media = load_media_playback_settings(
            &media_path,
            MediaPlaybackSettings::from_media_config(&cfg.media),
        );
        assert_eq!(loaded_media.mode, MediaPlaybackMode::Browser);
        assert_eq!(loaded_media.duck_volume, 35);
        assert!((loaded_media.radio_fixed_gain_db - -5.5).abs() < 1e-6);

        let store = StateStore::new(false);
        store.set_media_playback_settings(loaded_media);
        let srv = EngramHttpServer::new(cfg.clone(), store);

        let queue = Arc::new(GentleNotificationQueue::new(
            Arc::new(|| FsmState::Idle),
            Arc::new(Instant::now),
            Arc::new(|_| Box::pin(async { true })),
            loaded_dlg.notify_idle_silence_sec,
            loaded_dlg.notify_coalesce_window_sec,
            32,
        ));
        let mc = Arc::new(MediaClient::new(&cfg.media).unwrap());
        let oc = OpenCodeClient::new(cfg.opencode.clone(), None, None);
        srv.set_notification_queue(Arc::clone(&queue)).await;
        srv.set_media_client(Arc::clone(&mc)).await;
        srv.set_opencode_client(Arc::clone(&oc)).await;

        let router = srv.build_admin_router();
        let req = |method: Method, uri: &str, body: Option<String>| {
            let r = router.clone();
            let uri = uri.to_string();
            async move {
                let mut b = Request::builder()
                    .method(method)
                    .uri(&uri)
                    .header(header::AUTHORIZATION, "Bearer tok");
                let payload = match body {
                    Some(raw) => {
                        b = b.header(header::CONTENT_TYPE, "application/json");
                        Body::from(raw)
                    }
                    None => Body::empty(),
                };
                r.oneshot(b.body(payload).unwrap()).await.unwrap()
            }
        };

        // 1. Validation rejects out-of-range & invalid values with 400.
        for (uri, bad) in [
            ("/api/dialogue/settings", r#"{"approval_timeout_sec":4.9}"#),
            ("/api/dialogue/settings", r#"{"approval_timeout_sec":60.1}"#),
            ("/api/dialogue/settings", r#"{"notify_idle_silence_sec":0.4}"#),
            ("/api/dialogue/settings", r#"{"notify_idle_silence_sec":10.1}"#),
            ("/api/dialogue/settings", r#"{"notify_coalesce_window_sec":-0.1}"#),
            ("/api/dialogue/settings", r#"{"notify_coalesce_window_sec":60.5}"#),
            ("/api/media/playback-mode", r#"{"duck_volume":4}"#),
            ("/api/media/playback-mode", r#"{"duck_volume":81}"#),
            ("/api/media/playback-mode", r#"{"duck_volume":20.5}"#),
            ("/api/media/playback-mode", r#"{"radio_fixed_gain_db":-20.5}"#),
            ("/api/media/playback-mode", r#"{"radio_fixed_gain_db":10.5}"#),
            ("/api/opencode/settings", r#"{}"#),
            ("/api/opencode/settings", r#"{"tool_progress_feedback_sec":0.9}"#),
            ("/api/opencode/settings", r#"{"tool_progress_feedback_sec":15.1}"#),
        ] {
            let resp = req(Method::POST, uri, Some(bad.to_string())).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "expected 400 for {uri} {bad}");
        }

        // Rust validate() directly rejects NaN / Inf.
        assert!(DialogueRuntimeSettings { approval_timeout_sec: f64::NAN, ..Default::default() }.validate().is_err());
        assert!(DialogueRuntimeSettings { notify_idle_silence_sec: f64::INFINITY, ..Default::default() }.validate().is_err());
        assert!(DialogueRuntimeSettings { notify_coalesce_window_sec: f64::NEG_INFINITY, ..Default::default() }.validate().is_err());
        assert!(MediaPlaybackSettings { radio_fixed_gain_db: f64::NAN, ..Default::default() }.validate().is_err());
        assert!(OpenCodeRuntimeSettings { tool_progress_feedback_sec: f64::INFINITY }.validate().is_err());

        // 2. Dialogue POST persists, preserves unspecified fields, and updates notification queue live.
        let resp = req(
            Method::POST,
            "/api/dialogue/settings",
            Some(r#"{"approval_timeout_sec":30.0,"notify_idle_silence_sec":3.5,"notify_coalesce_window_sec":0.0}"#.to_string()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let persisted_dlg = load_dialogue_settings(&dlg_path, DialogueRuntimeSettings::default());
        assert_eq!(persisted_dlg.mode, crate::dialogue::policy::DialogueMode::QuestionOnly);
        assert!((persisted_dlg.approval_timeout_sec - 30.0).abs() < 1e-6);
        assert!((persisted_dlg.notify_idle_silence_sec - 3.5).abs() < 1e-6);
        assert!((persisted_dlg.notify_coalesce_window_sec - 0.0).abs() < 1e-6);
        let (q_idle, q_coalesce) = queue.timings();
        assert_eq!(q_idle, Duration::from_secs_f64(3.5));
        assert_eq!(q_coalesce, Duration::from_secs_f64(0.0));

        // 3. Media POST persists and updates MediaClient live.
        let resp = req(
            Method::POST,
            "/api/media/playback-mode",
            Some(r#"{"duck_volume":45,"radio_fixed_gain_db":-12.5}"#.to_string()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let media_body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 8192).await.unwrap()).unwrap();
        assert_eq!(media_body["duck_volume"], 45);
        assert_eq!(media_body["radio_fixed_gain_db"], -12.5);
        assert_eq!(mc.duck_volume(), 45);
        assert!((mc.duck_factor() - 0.45).abs() < 1e-5);
        assert!((mc.radio_fixed_gain_db() - -12.5).abs() < 1e-6);
        let persisted_media = load_media_playback_settings(&media_path, MediaPlaybackSettings::default());
        assert_eq!(persisted_media.duck_volume, 45);
        assert!((persisted_media.radio_fixed_gain_db - -12.5).abs() < 1e-6);

        // 4. OpenCode GET/POST persists, updates OpenCodeClient live, and blocks demo mode (409).
        let get_oc = req(Method::GET, "/api/opencode/settings", None).await;
        assert_eq!(get_oc.status(), StatusCode::OK);
        let get_oc_json: Value =
            serde_json::from_slice(&to_bytes(get_oc.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(get_oc_json["settings"]["tool_progress_feedback_sec"], 4.5);

        let demo_oc = req(
            Method::POST,
            "/api/opencode/settings?demo=degraded",
            Some(r#"{"tool_progress_feedback_sec":6.0}"#.to_string()),
        )
        .await;
        assert_eq!(demo_oc.status(), StatusCode::CONFLICT);

        let post_oc = req(
            Method::POST,
            "/api/opencode/settings",
            Some(r#"{"tool_progress_feedback_sec":7.5}"#.to_string()),
        )
        .await;
        assert_eq!(post_oc.status(), StatusCode::OK);
        assert!((oc.tool_progress_feedback_sec() - 7.5).abs() < 1e-6);
        assert!((oc.effective_config().tool_progress_feedback_sec - 7.5).abs() < 1e-6);
        let persisted_oc = load_opencode_settings(&oc_path, OpenCodeRuntimeSettings::default());
        assert!((persisted_oc.tool_progress_feedback_sec - 7.5).abs() < 1e-6);
    }

    #[tokio::test]
    async fn calendar_http_crud_subscription_rotation_and_feed_token_auth() {
        use axum::body::to_bytes;
        use tower::ServiceExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let db = Arc::new(ConversationDb::open(tmp.path().join("engram.db")).unwrap());

        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::secret("cal-admin-secret");
        let store = StateStore::new(false);
        let srv = EngramHttpServer::new(cfg, store);
        srv.set_conversation_db(Arc::clone(&db)).await;
        let router = srv.build_admin_router();

        // 1. Admin endpoints reject unauthenticated requests
        let unauth = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/calendar/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 2. Public feed rejects missing/invalid token before any token exists
        let feed_missing = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/calendar/feed.ics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(feed_missing.status(), StatusCode::UNAUTHORIZED);

        // 3. Create event via authenticated POST
        let create_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/calendar/events")
                    .header(header::AUTHORIZATION, "Bearer cal-admin-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "title": "Планирование спринта",
                            "description": "Подготовить бэклог",
                            "start_at": "2026-05-12T10:00:00Z",
                            "end_at": "2026-05-12T11:00:00Z",
                            "location": "Zoom",
                            "created_by": "ai"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_resp.status(), StatusCode::CREATED);
        let created_json: Value =
            serde_json::from_slice(&to_bytes(create_resp.into_body(), 16384).await.unwrap())
                .unwrap();
        let event_id = created_json["event"]["id"].as_str().unwrap().to_string();
        assert_eq!(created_json["event"]["created_by"], "ai");

        // 4. PATCH updates title and clears location via explicit null
        let patch_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri(format!("/api/calendar/events/{event_id}"))
                    .header(header::AUTHORIZATION, "Bearer cal-admin-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "title": "Синк спринта", "location": null }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(patch_resp.status(), StatusCode::OK);
        let patched_json: Value =
            serde_json::from_slice(&to_bytes(patch_resp.into_body(), 16384).await.unwrap())
                .unwrap();
        assert_eq!(patched_json["event"]["title"], "Синк спринта");
        assert!(patched_json["event"]["location"].is_null());

        // 5. Fetch subscription token & verify feed.ics with wrong vs valid token (NO admin bearer)
        let sub_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/calendar/subscription")
                    .header(header::AUTHORIZATION, "Bearer cal-admin-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sub_resp.status(), StatusCode::OK);
        let sub_json: Value =
            serde_json::from_slice(&to_bytes(sub_resp.into_body(), 8192).await.unwrap()).unwrap();
        let token1 = sub_json["ics_token"].as_str().unwrap().to_string();
        let feed_path1 = sub_json["feed_path"].as_str().unwrap().to_string();

        let feed_wrong = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/calendar/feed.ics?token=wrong-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(feed_wrong.status(), StatusCode::UNAUTHORIZED);

        let feed_ok = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(&feed_path1)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(feed_ok.status(), StatusCode::OK);
        assert_eq!(
            feed_ok.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/calendar; charset=utf-8"
        );
        let ics_body =
            String::from_utf8(to_bytes(feed_ok.into_body(), 32768).await.unwrap().to_vec())
                .unwrap();
        assert!(ics_body.contains("BEGIN:VCALENDAR\r\n"));
        assert!(ics_body.contains("SUMMARY:Синк спринта\r\n"));
        assert!(ics_body.contains("DESCRIPTION:Подготовить бэклог\r\n"));

        // 6. Rotate token -> old token fails immediately, new token succeeds
        let rot_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/calendar/subscription/rotate")
                    .header(header::AUTHORIZATION, "Bearer cal-admin-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rot_resp.status(), StatusCode::OK);
        let rot_json: Value =
            serde_json::from_slice(&to_bytes(rot_resp.into_body(), 8192).await.unwrap()).unwrap();
        let token2 = rot_json["ics_token"].as_str().unwrap().to_string();
        assert_ne!(token1, token2);

        let feed_old = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(&feed_path1)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(feed_old.status(), StatusCode::UNAUTHORIZED);

        let feed_new = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(rot_json["feed_path"].as_str().unwrap())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(feed_new.status(), StatusCode::OK);

        // 7. Authenticated export.ics downloads attachment; unauthenticated export is rejected
        let export_unauth = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/calendar/export.ics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(export_unauth.status(), StatusCode::UNAUTHORIZED);

        let export_ok = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/calendar/export.ics")
                    .header(header::AUTHORIZATION, "Bearer cal-admin-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(export_ok.status(), StatusCode::OK);
        assert_eq!(
            export_ok.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "attachment; filename=\"engram-calendar.ics\""
        );

        // 8. Delete event
        let del_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/api/calendar/events/{event_id}"))
                    .header(header::AUTHORIZATION, "Bearer cal-admin-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn tasks_api_supports_pagination_legacy_mode_and_demo_mode() {
        use tower::ServiceExt;

        let mut cfg = AppConfig::default();
        cfg.server.admin_token = crate::config::SecretString::default();
        let store = StateStore::new(false);
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ConversationDb::open(dir.path().join("engram.db")).unwrap());
        for i in 1..=12 {
            db.upsert_background_task(crate::db::BackgroundTaskRow {
                task_id: format!("t_{i:02}"),
                title: Some(format!("Задача {i}")),
                status: "completed".into(),
                kind: "background".into(),
                summary: Some(format!("Итог {i}")),
                progress: None,
                error: None,
                steps_json: None,
                output_tail: None,
                created_at_ms: i * 1000,
                updated_at_ms: i * 1000,
            })
            .await
            .unwrap();
        }
        let opencode = crate::opencode::client::OpenCodeClient::new(
            crate::config::OpenCodeConfig {
                mock_mode: true,
                ..Default::default()
            },
            Some(store.clone()),
            None,
        );
        let mgr = BackgroundTaskManager::new(opencode, store.clone(), None).await;
        mgr.set_db(Arc::clone(&db));

        let server = EngramHttpServer::new(cfg, store);
        server.set_task_manager(mgr).await;
        let router = server.build_admin_router();

        // 1. Paginated limit + offset
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/tasks?include_completed=1&limit=5&offset=5")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap(),
        )
        .unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["total"], 12);
        assert_eq!(body["limit"], 5);
        assert_eq!(body["offset"], 5);
        assert_eq!(body["has_more"], true);
        let tasks = body["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 5);
        assert_eq!(tasks[0]["task_id"], "t_07");

        // 2. Demo mode pagination with page=2&limit=2
        let demo_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/tasks?include_completed=1&demo=degraded&limit=2&page=2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(demo_resp.status(), StatusCode::OK);
        let demo_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(demo_resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(demo_body["ok"], true);
        assert_eq!(demo_body["total"], 5);
        assert_eq!(demo_body["offset"], 2);
        assert_eq!(demo_body["has_more"], true);
        assert_eq!(demo_body["tasks"].as_array().unwrap().len(), 2);
    }
}
