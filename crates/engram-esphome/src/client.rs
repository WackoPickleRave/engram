use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::entities::{
    build_light_command, build_number_command, build_select_command, build_switch_command,
    decode_entity_metadata, decode_typed_entity_state, EntityMetadata, EntityState,
    LightCommandParams,
};
use crate::error::EspHomeError;
use crate::proto;
use crate::transport::{connect_transport, RawPacket};
use crate::{
    decode_entity_info, decode_entity_state, EntityStateUpdate, EspHomeMessage,
    MSG_AUTHENTICATION_RESPONSE, MSG_DEVICE_INFO_RESPONSE, MSG_DISCONNECT_REQUEST,
    MSG_DISCONNECT_RESPONSE, MSG_HELLO_RESPONSE, MSG_LIST_ENTITIES_DONE_RESPONSE,
    MSG_PING_REQUEST, MSG_PING_RESPONSE, MSG_VOICE_ASSISTANT_ANNOUNCE_FINISHED,
    MSG_VOICE_ASSISTANT_AUDIO, MSG_VOICE_ASSISTANT_REQUEST,
};

/// Matches `aioesphomeapi.model.VoiceAssistantSubscriptionFlag.API_AUDIO = 1 << 2` (4).
/// `WAKE_WORD_AUDIO` (`1 << 3 = 8`) is intentionally disabled.
pub const VOICE_SUBSCRIBE_FLAG_API_AUDIO: u32 = 4;

#[derive(Debug, Clone)]
pub struct EspHomeClientConfig {
    pub host: String,
    pub port: u16,
    pub noise_psk: Option<String>,
    pub client_info: String,
    pub reconnect_min_sec: f64,
    pub reconnect_max_sec: f64,
    pub keepalive_interval_sec: f64,
    pub mock_mode: bool,
}

impl Default for EspHomeClientConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 6053,
            noise_psk: None,
            client_info: "engram-core".to_string(),
            reconnect_min_sec: 1.0,
            reconnect_max_sec: 30.0,
            keepalive_interval_sec: 20.0,
            mock_mode: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConnectedDeviceInfo {
    pub server_info: String,
    pub device_name: String,
    pub mac_address: String,
    pub voice_feature_flags: u32,
    pub entity_count: usize,
    pub entities: HashMap<u32, String>,
    pub entity_metas: HashMap<u32, EntityMetadata>,
}

#[derive(Debug, Clone)]
pub struct VoiceStartRequest {
    pub conversation_id: String,
    pub flags: u32,
    pub audio_settings: Option<proto::VoiceAssistantAudioSettings>,
    pub wake_word_phrase: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NamedEntityState {
    pub key: u32,
    pub name: String,
    pub bool_state: Option<bool>,
}

#[async_trait]
pub trait EspHomeEventHandler: Send + Sync + 'static {
    async fn on_connected(&self, _info: ConnectedDeviceInfo) {}
    async fn on_disconnected(&self, _expected: bool, _error: Option<String>) {}
    async fn on_entity_state(&self, _state: NamedEntityState) {}
    async fn on_typed_entity_state(&self, _state: EntityState) {}
    async fn on_voice_start(&self, _req: VoiceStartRequest) -> Option<u32> {
        Some(0)
    }
    async fn on_voice_stop(&self, _abort: bool) {}
    async fn on_voice_audio(&self, _data: Vec<u8>) {}
    async fn on_announce_finished(&self, _success: bool) {}
}

struct ActiveSession {
    tx: mpsc::Sender<RawPacket>,
    announce_waiter: Arc<Mutex<Option<oneshot::Sender<bool>>>>,
}

pub struct EspHomeClient {
    config: EspHomeClientConfig,
    handler: Arc<dyn EspHomeEventHandler>,
    connected: Arc<AtomicBool>,
    voice_run_active: Arc<AtomicBool>,
    session: Arc<Mutex<Option<ActiveSession>>>,
    stop_tx: watch::Sender<bool>,
    runner: Mutex<Option<JoinHandle<()>>>,
}

impl EspHomeClient {
    pub fn new(config: EspHomeClientConfig, handler: Arc<dyn EspHomeEventHandler>) -> Self {
        let (stop_tx, _) = watch::channel(false);
        Self {
            config,
            handler,
            connected: Arc::new(AtomicBool::new(false)),
            voice_run_active: Arc::new(AtomicBool::new(false)),
            session: Arc::new(Mutex::new(None)),
            stop_tx,
            runner: Mutex::new(None),
        }
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub fn is_voice_run_active(&self) -> bool {
        self.voice_run_active.load(Ordering::SeqCst)
    }

    pub async fn start(&self) {
        let _ = self.stop_tx.send(false);
        if self.config.mock_mode || self.config.host.trim().is_empty() {
            info!(
                "EspHomeClient started in {} mode (no TCP connection).",
                if self.config.mock_mode {
                    "mock"
                } else {
                    "unconfigured"
                }
            );
            return;
        }

        let mut guard = self.runner.lock().await;
        if guard.is_some() {
            return;
        }
        let cfg = self.config.clone();
        let handler = Arc::clone(&self.handler);
        let connected = Arc::clone(&self.connected);
        let voice_run_active = Arc::clone(&self.voice_run_active);
        let session = Arc::clone(&self.session);
        let stop_rx = self.stop_tx.subscribe();

        *guard = Some(tokio::spawn(async move {
            run_reconnect_loop(cfg, handler, connected, voice_run_active, session, stop_rx).await;
        }));
    }

    pub async fn stop(&self) {
        let _ = self.stop_tx.send(true);

        // Try graceful DisconnectRequest before tearing down.
        let _ = self.send_message(&proto::DisconnectRequest::default()).await;

        let handle = self.runner.lock().await.take();
        if let Some(mut h) = handle {
            if tokio::time::timeout(Duration::from_secs(3), &mut h)
                .await
                .is_err()
            {
                h.abort();
            }
        }
        self.connected.store(false, Ordering::SeqCst);
        self.voice_run_active.store(false, Ordering::SeqCst);
        let mut sess = self.session.lock().await;
        *sess = None;
    }

    pub async fn send_message<M: EspHomeMessage>(&self, msg: &M) -> Result<(), EspHomeError> {
        let tx = {
            let guard = self.session.lock().await;
            guard.as_ref().map(|s| s.tx.clone())
        };
        let Some(tx) = tx else {
            return Err(EspHomeError::NotConnected);
        };
        tx.send(RawPacket::encode_message(msg))
            .await
            .map_err(|_| EspHomeError::Closed)
    }

    pub async fn send_run_start(&self) -> Result<(), EspHomeError> {
        if !self.is_connected() {
            return Ok(());
        }
        let msg = proto::VoiceAssistantEventResponse {
            event_type: proto::VoiceAssistantEvent::VoiceAssistantRunStart as i32,
            data: Vec::new(),
        };
        self.send_message(&msg).await?;
        self.voice_run_active.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub async fn send_stt_end(&self, text: &str) -> Result<(), EspHomeError> {
        if !self.is_connected() {
            return Ok(());
        }
        let data = if text.is_empty() {
            Vec::new()
        } else {
            vec![proto::VoiceAssistantEventData {
                name: "text".to_string(),
                value: text.to_string(),
            }]
        };
        let msg = proto::VoiceAssistantEventResponse {
            event_type: proto::VoiceAssistantEvent::VoiceAssistantSttEnd as i32,
            data,
        };
        self.send_message(&msg).await
    }

    pub async fn send_run_end(&self) -> Result<(), EspHomeError> {
        if !self.is_connected() {
            self.voice_run_active.store(false, Ordering::SeqCst);
            return Ok(());
        }
        if !self.voice_run_active.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        let msg = proto::VoiceAssistantEventResponse {
            event_type: proto::VoiceAssistantEvent::VoiceAssistantRunEnd as i32,
            data: Vec::new(),
        };
        self.send_message(&msg).await
    }

    pub async fn send_light_command(&self, params: &LightCommandParams) -> Result<(), EspHomeError> {
        let cmd = build_light_command(params);
        self.send_message(&cmd).await
    }

    pub async fn send_number_command(&self, key: u32, state: f32) -> Result<(), EspHomeError> {
        let cmd = build_number_command(key, state);
        self.send_message(&cmd).await
    }

    pub async fn send_select_command(&self, key: u32, state: &str) -> Result<(), EspHomeError> {
        let cmd = build_select_command(key, state);
        self.send_message(&cmd).await
    }

    pub async fn send_switch_command(&self, key: u32, state: bool) -> Result<(), EspHomeError> {
        let cmd = build_switch_command(key, state);
        self.send_message(&cmd).await
    }

    pub async fn announce(
        &self,
        media_id: &str,
        text: &str,
        start_conversation: bool,
        timeout: Duration,
    ) -> Result<bool, EspHomeError> {
        let (tx, waiter_slot) = {
            let guard = self.session.lock().await;
            match guard.as_ref() {
                Some(s) => (s.tx.clone(), Arc::clone(&s.announce_waiter)),
                None => {
                    if self.config.mock_mode || self.config.host.trim().is_empty() {
                        return Ok(true);
                    }
                    return Err(EspHomeError::NotConnected);
                }
            }
        };

        let (done_tx, done_rx) = oneshot::channel();
        {
            let mut slot = waiter_slot.lock().await;
            *slot = Some(done_tx);
        }

        let req = proto::VoiceAssistantAnnounceRequest {
            media_id: media_id.to_string(),
            text: text.to_string(),
            preannounce_media_id: String::new(),
            start_conversation,
        };
        if let Err(e) = tx
            .send(RawPacket::encode_message(&req))
            .await
            .map_err(|_| EspHomeError::Closed)
        {
            let mut slot = waiter_slot.lock().await;
            *slot = None;
            return Err(e);
        }

        // Close any active Pulsar voice run immediately after queuing AnnounceRequest so Pulsar
        // transitions phase -> Idle (cancelling 30s/120s watchdog while keeping UiState::Speaking
        // and ducking active under announcing=true) and cleanly starts Automatic FollowUp on finish.
        if self.voice_run_active.swap(false, Ordering::SeqCst) {
            let run_end = proto::VoiceAssistantEventResponse {
                event_type: proto::VoiceAssistantEvent::VoiceAssistantRunEnd as i32,
                data: Vec::new(),
            };
            if let Err(e) = tx
                .send(RawPacket::encode_message(&run_end))
                .await
                .map_err(|_| EspHomeError::Closed)
            {
                let mut slot = waiter_slot.lock().await;
                *slot = None;
                return Err(e);
            }
        }

        match tokio::time::timeout(timeout, done_rx).await {
            Ok(Ok(success)) => Ok(success),
            Ok(Err(_)) => Err(EspHomeError::Closed),
            Err(_) => {
                let mut slot = waiter_slot.lock().await;
                *slot = None;
                Err(EspHomeError::Timeout(
                    "VoiceAssistantAnnounceFinished timed out".into(),
                ))
            }
        }
    }
}

async fn wait_for_stop(stop_rx: &mut watch::Receiver<bool>) {
    if *stop_rx.borrow() {
        return;
    }
    while stop_rx.changed().await.is_ok() {
        if *stop_rx.borrow() {
            return;
        }
    }
}

async fn run_reconnect_loop(
    cfg: EspHomeClientConfig,
    handler: Arc<dyn EspHomeEventHandler>,
    connected: Arc<AtomicBool>,
    voice_run_active: Arc<AtomicBool>,
    session_slot: Arc<Mutex<Option<ActiveSession>>>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let min_backoff = cfg.reconnect_min_sec.max(0.1);
    let max_backoff = cfg.reconnect_max_sec.max(min_backoff);
    let mut backoff = min_backoff;

    while !*stop_rx.borrow() {
        let res = run_single_connection(
            &cfg,
            &handler,
            &connected,
            &voice_run_active,
            &session_slot,
            &mut stop_rx,
        )
        .await;

        connected.store(false, Ordering::SeqCst);
        voice_run_active.store(false, Ordering::SeqCst);
        {
            let mut guard = session_slot.lock().await;
            if let Some(active) = guard.take() {
                if let Some(waiter) = active.announce_waiter.lock().await.take() {
                    let _ = waiter.send(false);
                }
            }
        }

        if *stop_rx.borrow() {
            handler.on_disconnected(true, None).await;
            break;
        }

        match res {
            Ok(true) => {
                backoff = min_backoff;
                handler.on_disconnected(true, None).await;
            }
            Ok(false) => {
                backoff = min_backoff;
                handler
                    .on_disconnected(false, Some("Connection closed by peer".to_string()))
                    .await;
            }
            Err(err) => {
                warn!(
                    "ESPHome connection error ({}:{}): {err}; retrying in {:.1}s",
                    cfg.host, cfg.port, backoff
                );
                handler.on_disconnected(false, Some(err.to_string())).await;
            }
        }

        if *stop_rx.borrow() {
            break;
        }
        tokio::select! {
            biased;
            _ = wait_for_stop(&mut stop_rx) => break,
            _ = tokio::time::sleep(Duration::from_secs_f64(backoff)) => {}
        }
        backoff = (backoff * 2.0).min(max_backoff);
    }
}

/// Returns Ok(true) on expected disconnect, Ok(false) on unexpected EOF, Err on error.
async fn run_single_connection(
    cfg: &EspHomeClientConfig,
    handler: &Arc<dyn EspHomeEventHandler>,
    connected: &Arc<AtomicBool>,
    voice_run_active: &Arc<AtomicBool>,
    session_slot: &Arc<Mutex<Option<ActiveSession>>>,
    stop_rx: &mut watch::Receiver<bool>,
) -> Result<bool, EspHomeError> {
    if *stop_rx.borrow() {
        return Ok(true);
    }
    let addr = format!("{}:{}", cfg.host.trim(), cfg.port);
    let stream = tokio::select! {
        biased;
        _ = wait_for_stop(stop_rx) => return Ok(true),
        res = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(&addr)) => {
            res.map_err(|_| EspHomeError::Timeout(format!("TCP connect to {addr}")))??
        }
    };

    let (mut reader, mut writer, _peer_info) =
        connect_transport(stream, cfg.noise_psk.as_deref()).await?;

    // 1. HelloRequest(1) / HelloResponse(2)
    writer
        .write_message(&proto::HelloRequest {
            client_info: cfg.client_info.clone(),
            api_version_major: 1,
            api_version_minor: 10,
            ..Default::default()
        })
        .await?;
    let hello_resp = wait_for_packet(&mut reader, &mut writer, MSG_HELLO_RESPONSE, 10)
        .await?
        .decode_message::<proto::HelloResponse>()?;

    // 2. Legacy AuthenticationRequest(3) / AuthenticationResponse(4) for API < 1.10 only.
    // ESPHome API >= 1.10 (e.g. live Pulsar v0.7.0 reporting 1.15) removed msg_type 3/4.
    if (hello_resp.api_version_major, hello_resp.api_version_minor) < (1, 10) {
        writer
            .write_message(&proto::AuthenticationRequest {
                password: String::new(),
            })
            .await?;
        let auth_resp = wait_for_packet(&mut reader, &mut writer, MSG_AUTHENTICATION_RESPONSE, 10)
            .await?
            .decode_message::<proto::AuthenticationResponse>()?;
        if auth_resp.invalid_password {
            return Err(EspHomeError::AuthFailed);
        }
    } else {
        debug!(
            "Skipping legacy ESPHome AuthenticationRequest for API {}.{}",
            hello_resp.api_version_major, hello_resp.api_version_minor
        );
    }

    // 3. DeviceInfoRequest(9) / DeviceInfoResponse(10)
    writer.write_message(&proto::DeviceInfoRequest {}).await?;
    let dev_info = wait_for_packet(&mut reader, &mut writer, MSG_DEVICE_INFO_RESPONSE, 10)
        .await?
        .decode_message::<proto::DeviceInfoResponse>()?;

    // 4. ListEntitiesRequest(11) .. ListEntitiesDoneResponse(19)
    writer.write_message(&proto::ListEntitiesRequest {}).await?;
    let mut entities: HashMap<u32, String> = HashMap::new();
    let mut entity_metas: HashMap<u32, EntityMetadata> = HashMap::new();
    let list_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let remaining = list_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(EspHomeError::Timeout(
                "ListEntitiesDoneResponse timed out".into(),
            ));
        }
        let pkt = tokio::time::timeout(remaining, reader.read_packet())
            .await
            .map_err(|_| EspHomeError::Timeout("ListEntities".into()))??;
        if pkt.msg_type == MSG_LIST_ENTITIES_DONE_RESPONSE {
            break;
        }
        if pkt.msg_type == MSG_PING_REQUEST {
            writer.write_message(&proto::PingResponse {}).await?;
            continue;
        }
        if let Some(meta) = decode_entity_metadata(pkt.msg_type, &pkt.payload) {
            entities.insert(meta.key(), meta.name().to_string());
            entity_metas.insert(meta.key(), meta);
        } else if let Some(info) = decode_entity_info(pkt.msg_type, &pkt.payload) {
            entities.insert(info.key, info.name);
        }
    }

    // 5. SubscribeStatesRequest(20)
    writer
        .write_message(&proto::SubscribeStatesRequest {})
        .await?;

    // 6. SubscribeVoiceAssistantRequest(89) with flags=4 (API_AUDIO), WAKE_WORD_AUDIO=8 disabled
    writer
        .write_message(&proto::SubscribeVoiceAssistantRequest {
            subscribe: true,
            flags: VOICE_SUBSCRIBE_FLAG_API_AUDIO,
        })
        .await?;

    let (tx, mut rx) = mpsc::channel::<RawPacket>(128);
    let announce_waiter: Arc<Mutex<Option<oneshot::Sender<bool>>>> = Arc::new(Mutex::new(None));

    {
        let mut guard = session_slot.lock().await;
        *guard = Some(ActiveSession {
            tx: tx.clone(),
            announce_waiter: Arc::clone(&announce_waiter),
        });
    }
    voice_run_active.store(false, Ordering::SeqCst);
    connected.store(true, Ordering::SeqCst);

    let info = ConnectedDeviceInfo {
        server_info: hello_resp.server_info,
        device_name: dev_info.name,
        mac_address: dev_info.mac_address,
        voice_feature_flags: dev_info.voice_assistant_feature_flags,
        entity_count: entities.len(),
        entities: entities.clone(),
        entity_metas: entity_metas.clone(),
    };
    info!(
        "Connected to ESPHome Native API {} (entities={}, voice_flags={})",
        addr, info.entity_count, info.voice_feature_flags
    );
    handler.on_connected(info).await;

    // Writer task
    let writer_task = tokio::spawn(async move {
        while let Some(pkt) = rx.recv().await {
            if let Err(err) = writer.write_packet(&pkt).await {
                debug!("ESPHome writer closed: {err}");
                break;
            }
        }
    });

    // Ordered voice/state dispatch task so audio frames and audio.end never race out of order.
    enum DispatchEvent {
        VoiceStart(VoiceStartRequest),
        VoiceAudio(Vec<u8>),
        VoiceStop(bool),
        AnnounceFinished(bool),
        EntityState(NamedEntityState),
        TypedEntityState(EntityState),
    }
    let (ev_tx, mut ev_rx) = mpsc::channel::<DispatchEvent>(256);
    let dispatch_handler = Arc::clone(handler);
    let dispatch_tx_reply = tx.clone();
    let dispatch_voice_run_active = Arc::clone(voice_run_active);
    let dispatch_task = tokio::spawn(async move {
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                DispatchEvent::VoiceStart(req) => {
                    let port_opt = dispatch_handler.on_voice_start(req).await;
                    let resp = match port_opt {
                        Some(port) => proto::VoiceAssistantResponse { port, error: false },
                        None => proto::VoiceAssistantResponse { port: 0, error: true },
                    };
                    let resp_ok = dispatch_tx_reply
                        .send(RawPacket::encode_message(&resp))
                        .await
                        .is_ok();
                    if resp_ok && port_opt.is_some() {
                        dispatch_voice_run_active.store(true, Ordering::SeqCst);
                        let run_start = proto::VoiceAssistantEventResponse {
                            event_type: proto::VoiceAssistantEvent::VoiceAssistantRunStart as i32,
                            data: Vec::new(),
                        };
                        if dispatch_tx_reply
                            .send(RawPacket::encode_message(&run_start))
                            .await
                            .is_err()
                        {
                            dispatch_voice_run_active.store(false, Ordering::SeqCst);
                        }
                    } else {
                        dispatch_voice_run_active.store(false, Ordering::SeqCst);
                    }
                }
                DispatchEvent::VoiceAudio(data) => {
                    dispatch_handler.on_voice_audio(data).await;
                }
                DispatchEvent::VoiceStop(abort) => {
                    if abort {
                        dispatch_voice_run_active.store(false, Ordering::SeqCst);
                    }
                    dispatch_handler.on_voice_stop(abort).await;
                }
                DispatchEvent::AnnounceFinished(success) => {
                    dispatch_handler.on_announce_finished(success).await;
                }
                DispatchEvent::EntityState(state) => {
                    dispatch_handler.on_entity_state(state).await;
                }
                DispatchEvent::TypedEntityState(state) => {
                    dispatch_handler.on_typed_entity_state(state).await;
                }
            }
        }
    });

    // Keepalive ping timer
    let ping_interval = Duration::from_secs_f64(cfg.keepalive_interval_sec.max(2.0));
    let mut ping_ticker = tokio::time::interval(ping_interval);
    ping_ticker.tick().await; // consume immediate tick
    let mut awaiting_pong = false;

    let mut expected_disconnect = false;
    loop {
        tokio::select! {
            biased;
            _ = wait_for_stop(stop_rx) => {
                let _ = tx.send(RawPacket::encode_message(&proto::DisconnectRequest::default())).await;
                expected_disconnect = true;
                break;
            }
            _ = ping_ticker.tick() => {
                if awaiting_pong {
                    writer_task.abort();
                    dispatch_task.abort();
                    return Err(EspHomeError::Timeout("PingResponse timeout".into()));
                }
                awaiting_pong = true;
                if tx.send(RawPacket::encode_message(&proto::PingRequest {})).await.is_err() {
                    break;
                }
            }
            pkt_res = reader.read_packet() => {
                let pkt = match pkt_res {
                    Ok(p) => p,
                    Err(EspHomeError::Closed) => break,
                    Err(e) => {
                        writer_task.abort();
                        dispatch_task.abort();
                        return Err(e);
                    }
                };
                match pkt.msg_type {
                    MSG_PING_REQUEST => {
                        let _ = tx.send(RawPacket::encode_message(&proto::PingResponse {})).await;
                    }
                    MSG_PING_RESPONSE => {
                        awaiting_pong = false;
                    }
                    MSG_DISCONNECT_REQUEST => {
                        let _ = tx.send(RawPacket::encode_message(&proto::DisconnectResponse {})).await;
                        expected_disconnect = true;
                        break;
                    }
                    MSG_DISCONNECT_RESPONSE => {
                        expected_disconnect = true;
                        break;
                    }
                    MSG_VOICE_ASSISTANT_REQUEST => {
                        let req = pkt.decode_message::<proto::VoiceAssistantRequest>()?;
                        if req.start {
                            let wake = if req.wake_word_phrase.is_empty() {
                                None
                            } else {
                                Some(req.wake_word_phrase)
                            };
                            let start_req = VoiceStartRequest {
                                conversation_id: req.conversation_id,
                                flags: req.flags,
                                audio_settings: req.audio_settings,
                                wake_word_phrase: wake,
                            };
                            let _ = ev_tx.send(DispatchEvent::VoiceStart(start_req)).await;
                        } else {
                            let _ = ev_tx.send(DispatchEvent::VoiceStop(true)).await;
                        }
                    }
                    MSG_VOICE_ASSISTANT_AUDIO => {
                        // Accept data (1), end (2), data2 (3); ignore data2 safely.
                        let audio = pkt.decode_message::<proto::VoiceAssistantAudio>()?;
                        let _ = audio.data2;
                        if !audio.data.is_empty() {
                            let _ = ev_tx.send(DispatchEvent::VoiceAudio(audio.data)).await;
                        }
                        if audio.end {
                            let _ = ev_tx.send(DispatchEvent::VoiceStop(false)).await;
                        }
                    }
                    MSG_VOICE_ASSISTANT_ANNOUNCE_FINISHED => {
                        let fin = pkt.decode_message::<proto::VoiceAssistantAnnounceFinished>()?;
                        if let Some(waiter) = announce_waiter.lock().await.take() {
                            let _ = waiter.send(fin.success);
                        }
                        let _ = ev_tx.send(DispatchEvent::AnnounceFinished(fin.success)).await;
                    }
                    other => {
                        if let Some(typed_state) = decode_typed_entity_state(other, &pkt.payload) {
                            let _ = ev_tx
                                .send(DispatchEvent::TypedEntityState(typed_state))
                                .await;
                        }
                        if let Some(EntityStateUpdate { key, bool_state }) =
                            decode_entity_state(other, &pkt.payload)
                        {
                            let name = entities
                                .get(&key)
                                .cloned()
                                .unwrap_or_else(|| key.to_string());
                            let _ = ev_tx
                                .send(DispatchEvent::EntityState(NamedEntityState {
                                    key,
                                    name,
                                    bool_state,
                                }))
                                .await;
                        }
                    }
                }
            }
        }
    }

    drop(ev_tx);
    drop(tx);
    let mut dispatch_task = dispatch_task;
    if tokio::time::timeout(Duration::from_secs(1), &mut dispatch_task)
        .await
        .is_err()
    {
        dispatch_task.abort();
    }
    let mut writer_task = writer_task;
    if tokio::time::timeout(Duration::from_secs(1), &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
    }
    Ok(expected_disconnect)
}

async fn wait_for_packet(
    reader: &mut crate::transport::FrameReader,
    writer: &mut crate::transport::FrameWriter,
    expected_msg_type: u32,
    timeout_sec: u64,
) -> Result<RawPacket, EspHomeError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_sec);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(EspHomeError::Timeout(format!(
                "waiting for msg_type {expected_msg_type}"
            )));
        }
        let pkt = tokio::time::timeout(remaining, reader.read_packet())
            .await
            .map_err(|_| EspHomeError::Timeout(format!("msg_type {expected_msg_type}")))??;
        if pkt.msg_type == MSG_PING_REQUEST {
            writer.write_message(&proto::PingResponse {}).await?;
            continue;
        }
        if pkt.msg_type == expected_msg_type {
            return Ok(pkt);
        }
    }
}
