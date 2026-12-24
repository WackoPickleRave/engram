use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use engram_esphome::proto;
use engram_esphome::{
    accept_noise_transport, ConnectedDeviceInfo, EspHomeClient, EspHomeClientConfig,
    EspHomeEventHandler, FrameReader, FrameWriter, NamedEntityState, RawPacket, VoiceStartRequest,
    MSG_AUTHENTICATION_REQUEST, MSG_DEVICE_INFO_REQUEST, MSG_HELLO_REQUEST,
    MSG_LIST_ENTITIES_REQUEST, MSG_SUBSCRIBE_STATES_REQUEST,
    MSG_SUBSCRIBE_VOICE_ASSISTANT_REQUEST, MSG_VOICE_ASSISTANT_ANNOUNCE_REQUEST,
    MSG_VOICE_ASSISTANT_EVENT_RESPONSE, MSG_VOICE_ASSISTANT_RESPONSE,
    VOICE_SUBSCRIBE_FLAG_API_AUDIO,
};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify};

#[derive(Default)]
struct RecordedEvents {
    connected: Option<ConnectedDeviceInfo>,
    voice_starts: Vec<VoiceStartRequest>,
    voice_audio: Vec<Vec<u8>>,
    voice_stops: Vec<bool>,
    announce_finished: Vec<bool>,
    entity_states: Vec<NamedEntityState>,
}

struct TestHandler {
    events: Arc<Mutex<RecordedEvents>>,
    notify: Arc<Notify>,
}

impl TestHandler {
    fn new() -> (Arc<Self>, Arc<Mutex<RecordedEvents>>, Arc<Notify>) {
        let events = Arc::new(Mutex::new(RecordedEvents::default()));
        let notify = Arc::new(Notify::new());
        let h = Arc::new(Self {
            events: Arc::clone(&events),
            notify: Arc::clone(&notify),
        });
        (h, events, notify)
    }
}

#[async_trait]
impl EspHomeEventHandler for TestHandler {
    async fn on_connected(&self, info: ConnectedDeviceInfo) {
        self.events.lock().await.connected = Some(info);
        self.notify.notify_waiters();
    }

    async fn on_entity_state(&self, state: NamedEntityState) {
        self.events.lock().await.entity_states.push(state);
        self.notify.notify_waiters();
    }

    async fn on_voice_start(&self, req: VoiceStartRequest) -> Option<u32> {
        self.events.lock().await.voice_starts.push(req);
        self.notify.notify_waiters();
        Some(0)
    }

    async fn on_voice_stop(&self, abort: bool) {
        self.events.lock().await.voice_stops.push(abort);
        self.notify.notify_waiters();
    }

    async fn on_voice_audio(&self, data: Vec<u8>) {
        self.events.lock().await.voice_audio.push(data);
        self.notify.notify_waiters();
    }

    async fn on_announce_finished(&self, success: bool) {
        self.events.lock().await.announce_finished.push(success);
        self.notify.notify_waiters();
    }
}

async fn run_mock_pulsar_session(
    mut reader: FrameReader,
    mut writer: FrameWriter,
    api_version: (u32, u32),
) -> (Vec<RawPacket>, Vec<proto::VoiceAssistantEventResponse>) {
    let mut received_packets = Vec::new();

    // 1. HelloRequest -> HelloResponse
    let pkt = reader.read_packet().await.unwrap();
    assert_eq!(pkt.msg_type, MSG_HELLO_REQUEST);
    let hello: proto::HelloRequest = pkt.decode_message().unwrap();
    assert_eq!(hello.client_info, "engram-core");
    received_packets.push(pkt);
    writer
        .write_message(&proto::HelloResponse {
            api_version_major: api_version.0,
            api_version_minor: api_version.1,
            server_info: "pulsar-test".into(),
            name: "yandex-station-2".into(),
            ..Default::default()
        })
        .await
        .unwrap();

    // 2. Legacy empty AuthenticationRequest -> AuthenticationResponse (API < 1.10 only)
    if api_version < (1, 10) {
        let pkt = reader.read_packet().await.unwrap();
        assert_eq!(pkt.msg_type, MSG_AUTHENTICATION_REQUEST);
        let auth: proto::AuthenticationRequest = pkt.decode_message().unwrap();
        assert_eq!(auth.password, "");
        received_packets.push(pkt);
        writer
            .write_message(&proto::AuthenticationResponse {
                invalid_password: false,
            })
            .await
            .unwrap();
    }

    // 3. DeviceInfoRequest -> DeviceInfoResponse
    let pkt = reader.read_packet().await.unwrap();
    if api_version >= (1, 10) {
        assert_ne!(
            pkt.msg_type, MSG_AUTHENTICATION_REQUEST,
            "client must not send AuthenticationRequest(3) when server API >= 1.10"
        );
    }
    assert_eq!(pkt.msg_type, MSG_DEVICE_INFO_REQUEST);
    received_packets.push(pkt);
    writer
        .write_message(&proto::DeviceInfoResponse {
            name: "yandex-station-2".into(),
            mac_address: "AA:BB:CC:DD:EE:FF".into(),
            voice_assistant_feature_flags: 61,
            ..Default::default()
        })
        .await
        .unwrap();

    // 4. ListEntitiesRequest -> Switch(mute), Event(button), Done
    let pkt = reader.read_packet().await.unwrap();
    assert_eq!(pkt.msg_type, MSG_LIST_ENTITIES_REQUEST);
    received_packets.push(pkt);
    writer
        .write_message(&proto::ListEntitiesSwitchResponse {
            key: 1001,
            name: "Microphone Mute".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    writer
        .write_message(&proto::ListEntitiesEventResponse {
            key: 1002,
            name: "Action Button".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    writer
        .write_message(&proto::ListEntitiesDoneResponse {})
        .await
        .unwrap();

    // 5. SubscribeStatesRequest & SubscribeVoiceAssistantRequest(flags=4)
    let pkt = reader.read_packet().await.unwrap();
    assert_eq!(pkt.msg_type, MSG_SUBSCRIBE_STATES_REQUEST);
    received_packets.push(pkt);

    let pkt = reader.read_packet().await.unwrap();
    assert_eq!(pkt.msg_type, MSG_SUBSCRIBE_VOICE_ASSISTANT_REQUEST);
    let sub: proto::SubscribeVoiceAssistantRequest = pkt.decode_message().unwrap();
    assert!(sub.subscribe);
    assert_eq!(sub.flags, VOICE_SUBSCRIBE_FLAG_API_AUDIO);
    received_packets.push(pkt);

    // Emit entity states: mute=true + button event
    writer
        .write_message(&proto::SwitchStateResponse {
            key: 1001,
            state: true,
            ..Default::default()
        })
        .await
        .unwrap();
    writer
        .write_message(&proto::EventResponse {
            key: 1002,
            event_type: "press".into(),
            ..Default::default()
        })
        .await
        .unwrap();

    // Emit VoiceAssistantRequest(start=true) -> expect VoiceAssistantResponse(port=0, error=false)
    writer
        .write_message(&proto::VoiceAssistantRequest {
            start: true,
            conversation_id: "conv-1".into(),
            flags: 1,
            audio_settings: Some(proto::VoiceAssistantAudioSettings {
                noise_suppression_level: 1,
                auto_gain: 2,
                volume_multiplier: 1.0,
            }),
            wake_word_phrase: "Алиса".into(),
            ..Default::default()
        })
        .await
        .unwrap();

    let resp_pkt = reader.read_packet().await.unwrap();
    assert_eq!(resp_pkt.msg_type, MSG_VOICE_ASSISTANT_RESPONSE);
    let va_resp: proto::VoiceAssistantResponse = resp_pkt.decode_message().unwrap();
    assert_eq!(va_resp.port, 0);
    assert!(!va_resp.error);

    // Immediately after VoiceAssistantResponse(error=false), expect VOICE_ASSISTANT_RUN_START
    let run_start_pkt = reader.read_packet().await.unwrap();
    assert_eq!(run_start_pkt.msg_type, MSG_VOICE_ASSISTANT_EVENT_RESPONSE);
    let run_start_ev: proto::VoiceAssistantEventResponse = run_start_pkt.decode_message().unwrap();
    assert_eq!(
        run_start_ev.event_type,
        proto::VoiceAssistantEvent::VoiceAssistantRunStart as i32
    );

    // Emit VoiceAssistantAudio with data + data2 (ignored), then end=true
    writer
        .write_message(&proto::VoiceAssistantAudio {
            data: vec![1, 2, 3, 4],
            end: false,
            data2: vec![9, 9, 9],
        })
        .await
        .unwrap();
    writer
        .write_message(&proto::VoiceAssistantAudio {
            data: vec![],
            end: true,
            data2: vec![],
        })
        .await
        .unwrap();

    // Emit VoiceAssistantRequest(start=false) -> abort stop
    writer
        .write_message(&proto::VoiceAssistantRequest {
            start: false,
            ..Default::default()
        })
        .await
        .unwrap();

    // Expect RUN_START (from explicit send_run_start after abort), STT_END, AnnounceRequest -> send AnnounceFinished, then RUN_END
    let mut voice_events = Vec::new();
    let mut got_announce = false;
    while voice_events.len() < 3 || !got_announce {
        let pkt = reader.read_packet().await.unwrap();
        match pkt.msg_type {
            MSG_VOICE_ASSISTANT_EVENT_RESPONSE => {
                voice_events.push(pkt.decode_message::<proto::VoiceAssistantEventResponse>().unwrap());
            }
            MSG_VOICE_ASSISTANT_ANNOUNCE_REQUEST => {
                let ann: proto::VoiceAssistantAnnounceRequest = pkt.decode_message().unwrap();
                assert_eq!(ann.media_id, "http://192.0.2.10:18095/tts/clip1.wav");
                assert_eq!(ann.text, "Привет");
                assert_eq!(ann.preannounce_media_id, "");
                assert!(ann.start_conversation);
                got_announce = true;
                writer
                    .write_message(&proto::VoiceAssistantAnnounceFinished { success: true })
                    .await
                    .unwrap();
            }
            _ => {}
        }
    }

    (received_packets, voice_events)
}

async fn run_full_voice_roundtrip(noise_psk: Option<String>, api_version: (u32, u32)) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server_psk = noise_psk.clone();
    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, writer) = match server_psk {
            Some(psk) => accept_noise_transport(stream, &psk, "yandex-station-2")
                .await
                .unwrap(),
            None => {
                let (r, w) = stream.into_split();
                (FrameReader::Plaintext(r), FrameWriter::Plaintext(w))
            }
        };
        run_mock_pulsar_session(reader, writer, api_version).await
    });

    let (handler, events, _notify) = TestHandler::new();
    let client = EspHomeClient::new(
        EspHomeClientConfig {
            host: "127.0.0.1".into(),
            port,
            noise_psk,
            client_info: "engram-core".into(),
            reconnect_min_sec: 0.1,
            reconnect_max_sec: 0.5,
            keepalive_interval_sec: 30.0,
            mock_mode: false,
        },
        handler,
    );
    client.start().await;

    // Wait for connection and incoming voice frames
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let done = {
                let ev = events.lock().await;
                ev.connected.is_some()
                    && ev.entity_states.len() >= 2
                    && ev.voice_starts.len() == 1
                    && ev.voice_audio.len() == 1
                    && ev.voice_stops.len() == 2
            };
            if done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for ESPHome events");

    {
        let ev = events.lock().await;
        let info = ev.connected.as_ref().unwrap();
        assert_eq!(info.entity_count, 2);
        assert_eq!(info.voice_feature_flags, 61);
        assert_eq!(ev.voice_starts[0].conversation_id, "conv-1");
        assert_eq!(ev.voice_starts[0].wake_word_phrase.as_deref(), Some("Алиса"));
        assert_eq!(ev.voice_audio[0], vec![1, 2, 3, 4]);
        assert!(ev.voice_stops.contains(&false));
        assert!(ev.voice_stops.contains(&true));
        assert!(ev
            .entity_states
            .iter()
            .any(|s| s.name == "Microphone Mute" && s.bool_state == Some(true)));
        assert!(ev
            .entity_states
            .iter()
            .any(|s| s.name == "Action Button" && s.bool_state.is_none()));
    }

    // Incoming VoiceAssistantRequest(start=false) already closed the voice run on Pulsar's side
    assert!(!client.is_voice_run_active());

    client.send_run_start().await.unwrap();
    assert!(client.is_voice_run_active());
    client.send_stt_end("привет").await.unwrap();
    let ok = client
        .announce(
            "http://192.0.2.10:18095/tts/clip1.wav",
            "Привет",
            true,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert!(ok);
    assert!(!client.is_voice_run_active());
    client.send_run_end().await.unwrap();

    let (_pkts, voice_events) = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        voice_events[0].event_type,
        proto::VoiceAssistantEvent::VoiceAssistantRunStart as i32
    );
    assert_eq!(
        voice_events[1].event_type,
        proto::VoiceAssistantEvent::VoiceAssistantSttEnd as i32
    );
    assert_eq!(voice_events[1].data.len(), 1);
    assert_eq!(voice_events[1].data[0].name, "text");
    assert_eq!(voice_events[1].data[0].value, "привет");
    assert_eq!(
        voice_events[2].event_type,
        proto::VoiceAssistantEvent::VoiceAssistantRunEnd as i32
    );

    client.stop().await;
}

#[tokio::test]
async fn test_esphome_plaintext_full_voice_pipeline_and_entities() {
    // Modern Pulsar v0.7.0 (API 1.15): skips AuthenticationRequest(3) and proceeds directly to DeviceInfoRequest(9)
    run_full_voice_roundtrip(None, (1, 15)).await;
}

#[tokio::test]
async fn test_esphome_noise_psk_full_voice_pipeline_and_entities() {
    let psk = base64::engine::general_purpose::STANDARD.encode([0x42u8; 32]);
    run_full_voice_roundtrip(Some(psk), (1, 15)).await;
}

#[tokio::test]
async fn test_esphome_legacy_api_1_9_handshake_and_voice_pipeline() {
    // Legacy server (API 1.9): sends AuthenticationRequest(3), receives AuthenticationResponse(4), then DeviceInfoRequest(9)
    run_full_voice_roundtrip(None, (1, 9)).await;
}

#[tokio::test]
async fn test_esphome_noise_wrong_psk_and_legacy_auth_rejection() {
    // 1. Wrong Noise PSK fails handshake cleanly
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_psk = base64::engine::general_purpose::STANDARD.encode([0x11u8; 32]);
    let client_psk = base64::engine::general_purpose::STANDARD.encode([0x22u8; 32]);

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        accept_noise_transport(stream, &server_psk, "station").await
    });
    let client_stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let res = engram_esphome::connect_transport(client_stream, Some(&client_psk)).await;
    assert!(res.is_err());
    assert!(server_task.await.unwrap().is_err());

    // 2. Legacy API 1.9 AuthenticationResponse(invalid_password=true) surfaces disconnect error
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port2 = listener2.local_addr().unwrap().port();
    let srv2 = tokio::spawn(async move {
        let (stream, _) = listener2.accept().await.unwrap();
        let (r, w) = stream.into_split();
        let mut reader = FrameReader::Plaintext(r);
        let mut writer = FrameWriter::Plaintext(w);
        let hello_pkt = reader.read_packet().await.unwrap();
        assert_eq!(hello_pkt.msg_type, MSG_HELLO_REQUEST);
        writer
            .write_message(&proto::HelloResponse {
                api_version_major: 1,
                api_version_minor: 9,
                server_info: "pulsar".into(),
                name: "station".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let auth_pkt = reader.read_packet().await.unwrap();
        assert_eq!(auth_pkt.msg_type, MSG_AUTHENTICATION_REQUEST);
        writer
            .write_message(&proto::AuthenticationResponse {
                invalid_password: true,
            })
            .await
            .unwrap();
    });

    struct DisconnectSpy(Arc<Mutex<Option<String>>>);
    #[async_trait]
    impl EspHomeEventHandler for DisconnectSpy {
        async fn on_disconnected(&self, _expected: bool, error: Option<String>) {
            *self.0.lock().await = error;
        }
    }
    let last_err = Arc::new(Mutex::new(None));
    let client = EspHomeClient::new(
        EspHomeClientConfig {
            host: "127.0.0.1".into(),
            port: port2,
            reconnect_min_sec: 10.0,
            reconnect_max_sec: 10.0,
            ..Default::default()
        },
        Arc::new(DisconnectSpy(Arc::clone(&last_err))),
    );
    client.start().await;
    srv2.await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if last_err.lock().await.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let err_msg = last_err.lock().await.clone().unwrap();
    assert!(err_msg.contains("authentication failed"), "unexpected error: {err_msg}");
    client.stop().await;
}

#[tokio::test]
async fn test_pulsar_voice_run_lifecycle_and_no_spurious_run_end() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let phase2_gate = Arc::new(tokio::sync::Notify::new());
    let phase2_gate_srv = Arc::clone(&phase2_gate);

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (r, w) = stream.into_split();
        let mut reader = FrameReader::Plaintext(r);
        let mut writer = FrameWriter::Plaintext(w);

        // Handshake (API 1.15, no legacy auth)
        let pkt = reader.read_packet().await.unwrap();
        assert_eq!(pkt.msg_type, MSG_HELLO_REQUEST);
        writer
            .write_message(&proto::HelloResponse {
                api_version_major: 1,
                api_version_minor: 15,
                server_info: "pulsar 0.7.0".into(),
                name: "station-2".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let pkt = reader.read_packet().await.unwrap();
        assert_eq!(pkt.msg_type, MSG_DEVICE_INFO_REQUEST);
        writer
            .write_message(&proto::DeviceInfoResponse {
                name: "station-2".into(),
                voice_assistant_feature_flags: 61,
                ..Default::default()
            })
            .await
            .unwrap();
        let pkt = reader.read_packet().await.unwrap();
        assert_eq!(pkt.msg_type, MSG_LIST_ENTITIES_REQUEST);
        writer
            .write_message(&proto::ListEntitiesDoneResponse {})
            .await
            .unwrap();
        let pkt = reader.read_packet().await.unwrap();
        assert_eq!(pkt.msg_type, MSG_SUBSCRIBE_STATES_REQUEST);
        let pkt = reader.read_packet().await.unwrap();
        assert_eq!(pkt.msg_type, MSG_SUBSCRIBE_VOICE_ASSISTANT_REQUEST);

        let mut trace: Vec<&'static str> = Vec::new();

        // Phase 1: Wake word VoiceStart -> expect Response(port=0, error=false), then RUN_START
        writer
            .write_message(&proto::VoiceAssistantRequest {
                start: true,
                conversation_id: "turn-1".into(),
                wake_word_phrase: "Алиса".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let p1 = reader.read_packet().await.unwrap();
        assert_eq!(p1.msg_type, MSG_VOICE_ASSISTANT_RESPONSE);
        let resp1: proto::VoiceAssistantResponse = p1.decode_message().unwrap();
        assert_eq!(resp1.port, 0);
        assert!(!resp1.error);
        trace.push("response_1");

        let p2 = reader.read_packet().await.unwrap();
        assert_eq!(p2.msg_type, MSG_VOICE_ASSISTANT_EVENT_RESPONSE);
        let ev2: proto::VoiceAssistantEventResponse = p2.decode_message().unwrap();
        assert_eq!(
            ev2.event_type,
            proto::VoiceAssistantEvent::VoiceAssistantRunStart as i32
        );
        trace.push("run_start_1");

        // Expect STT_END, then AnnounceRequest, then immediate RUN_END BEFORE AnnounceFinished!
        let p3 = reader.read_packet().await.unwrap();
        assert_eq!(p3.msg_type, MSG_VOICE_ASSISTANT_EVENT_RESPONSE);
        let ev3: proto::VoiceAssistantEventResponse = p3.decode_message().unwrap();
        assert_eq!(
            ev3.event_type,
            proto::VoiceAssistantEvent::VoiceAssistantSttEnd as i32
        );
        trace.push("stt_end_1");

        let p4 = reader.read_packet().await.unwrap();
        assert_eq!(p4.msg_type, MSG_VOICE_ASSISTANT_ANNOUNCE_REQUEST);
        let ann4: proto::VoiceAssistantAnnounceRequest = p4.decode_message().unwrap();
        assert!(ann4.start_conversation);
        trace.push("announce_req_1");

        let p5 = reader.read_packet().await.unwrap();
        assert_eq!(p5.msg_type, MSG_VOICE_ASSISTANT_EVENT_RESPONSE);
        let ev5: proto::VoiceAssistantEventResponse = p5.decode_message().unwrap();
        assert_eq!(
            ev5.event_type,
            proto::VoiceAssistantEvent::VoiceAssistantRunEnd as i32
        );
        trace.push("run_end_after_announce_1");

        // Playback finishes -> send AnnounceFinished, then wait for client test assertion barrier
        // before starting Phase 2 Automatic FollowUp so there is no race on is_voice_run_active().
        writer
            .write_message(&proto::VoiceAssistantAnnounceFinished { success: true })
            .await
            .unwrap();
        phase2_gate_srv.notified().await;

        // Phase 2: Automatic FollowUp VoiceStart -> Response + RUN_START
        writer
            .write_message(&proto::VoiceAssistantRequest {
                start: true,
                conversation_id: "turn-2-followup".into(),
                wake_word_phrase: String::new(),
                ..Default::default()
            })
            .await
            .unwrap();

        let p6 = reader.read_packet().await.unwrap();
        assert_eq!(p6.msg_type, MSG_VOICE_ASSISTANT_RESPONSE);
        let resp6: proto::VoiceAssistantResponse = p6.decode_message().unwrap();
        assert!(!resp6.error);
        trace.push("response_2_followup");

        let p7 = reader.read_packet().await.unwrap();
        assert_eq!(p7.msg_type, MSG_VOICE_ASSISTANT_EVENT_RESPONSE);
        let ev7: proto::VoiceAssistantEventResponse = p7.decode_message().unwrap();
        assert_eq!(
            ev7.event_type,
            proto::VoiceAssistantEvent::VoiceAssistantRunStart as i32
        );
        trace.push("run_start_2_followup");

        // Phase 3: SilenceTimeout -> RUN_END without ERROR
        let p8 = reader.read_packet().await.unwrap();
        assert_eq!(p8.msg_type, MSG_VOICE_ASSISTANT_EVENT_RESPONSE);
        let ev8: proto::VoiceAssistantEventResponse = p8.decode_message().unwrap();
        assert_eq!(
            ev8.event_type,
            proto::VoiceAssistantEvent::VoiceAssistantRunEnd as i32
        );
        trace.push("run_end_silence");

        // Phase 4: Proactive/one-shot announce when NO voice run is active -> AnnounceRequest ONLY,
        // NO RUN_END before AnnounceFinished and NO RUN_END on subsequent send_run_end()!
        let p9 = reader.read_packet().await.unwrap();
        assert_eq!(p9.msg_type, MSG_VOICE_ASSISTANT_ANNOUNCE_REQUEST);
        trace.push("proactive_announce_req");

        // Ensure no spurious RUN_END arrives before we reply with AnnounceFinished
        let spurious_before_fin =
            tokio::time::timeout(Duration::from_millis(80), reader.read_packet()).await;
        assert!(
            spurious_before_fin.is_err(),
            "must NOT send RUN_END when announcing without an active voice run"
        );
        writer
            .write_message(&proto::VoiceAssistantAnnounceFinished { success: true })
            .await
            .unwrap();

        // Client calls send_run_end() again when inactive, then stop() sends DisconnectRequest
        let p10 = reader.read_packet().await.unwrap();
        assert_eq!(
            p10.msg_type, engram_esphome::MSG_DISCONNECT_REQUEST,
            "must NOT send spurious RUN_END when voice_run_active is false"
        );
        trace
    });

    let (handler, events, _notify) = TestHandler::new();
    let client = EspHomeClient::new(
        EspHomeClientConfig {
            host: "127.0.0.1".into(),
            port,
            reconnect_min_sec: 0.1,
            reconnect_max_sec: 0.5,
            keepalive_interval_sec: 30.0,
            ..Default::default()
        },
        handler,
    );
    client.start().await;

    // Wait for first VoiceStart
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if !events.lock().await.voice_starts.is_empty() && client.is_voice_run_active() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    client.send_stt_end("привет").await.unwrap();
    let ok = client
        .announce("http://192.0.2.10:18095/tts/reply1.wav", "Привет", true, Duration::from_secs(3))
        .await
        .unwrap();
    assert!(ok);
    assert!(
        !client.is_voice_run_active(),
        "announce must have closed voice_run_active before AnnounceFinished"
    );
    phase2_gate.notify_one();

    // Wait for Automatic FollowUp VoiceStart
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if events.lock().await.voice_starts.len() >= 2 && client.is_voice_run_active() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // SilenceTimeout closes the FollowUp run cleanly with RUN_END (no ERROR)
    client.send_run_end().await.unwrap();
    assert!(!client.is_voice_run_active());

    // Proactive / speak_one_shot announce when NO voice run is active -> must not send RUN_END
    let ok2 = client
        .announce("http://192.0.2.10:18095/tts/notify.wav", "Напоминание", false, Duration::from_secs(3))
        .await
        .unwrap();
    assert!(ok2);
    // Extra send_run_end when inactive -> no-op
    client.send_run_end().await.unwrap();

    client.stop().await;

    let trace = tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        trace,
        vec![
            "response_1",
            "run_start_1",
            "stt_end_1",
            "announce_req_1",
            "run_end_after_announce_1",
            "response_2_followup",
            "run_start_2_followup",
            "run_end_silence",
            "proactive_announce_req",
        ]
    );
}

#[tokio::test]
async fn test_pulsar_voice_stop_false_preserves_run_and_abort_resets_run_without_spurious_run_end() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let abort_gate = Arc::new(tokio::sync::Notify::new());
    let abort_gate_srv = Arc::clone(&abort_gate);

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (r, w) = stream.into_split();
        let mut reader = FrameReader::Plaintext(r);
        let mut writer = FrameWriter::Plaintext(w);

        // Handshake (API 1.15)
        assert_eq!(reader.read_packet().await.unwrap().msg_type, MSG_HELLO_REQUEST);
        writer
            .write_message(&proto::HelloResponse {
                api_version_major: 1,
                api_version_minor: 15,
                server_info: "pulsar 0.7.0".into(),
                name: "station-2".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(reader.read_packet().await.unwrap().msg_type, MSG_DEVICE_INFO_REQUEST);
        writer
            .write_message(&proto::DeviceInfoResponse {
                name: "station-2".into(),
                voice_assistant_feature_flags: 61,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(reader.read_packet().await.unwrap().msg_type, MSG_LIST_ENTITIES_REQUEST);
        writer
            .write_message(&proto::ListEntitiesDoneResponse {})
            .await
            .unwrap();
        assert_eq!(reader.read_packet().await.unwrap().msg_type, MSG_SUBSCRIBE_STATES_REQUEST);
        assert_eq!(
            reader.read_packet().await.unwrap().msg_type,
            MSG_SUBSCRIBE_VOICE_ASSISTANT_REQUEST
        );

        // 1. VoiceStart -> Response + RUN_START
        writer
            .write_message(&proto::VoiceAssistantRequest {
                start: true,
                conversation_id: "turn-stop-test".into(),
                wake_word_phrase: "Алиса".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            reader.read_packet().await.unwrap().msg_type,
            MSG_VOICE_ASSISTANT_RESPONSE
        );
        let ev = reader
            .read_packet()
            .await
            .unwrap()
            .decode_message::<proto::VoiceAssistantEventResponse>()
            .unwrap();
        assert_eq!(
            ev.event_type,
            proto::VoiceAssistantEvent::VoiceAssistantRunStart as i32
        );

        // 2. VoiceAssistantAudio { end: true } -> VoiceStop(false), must KEEP voice_run_active == true
        writer
            .write_message(&proto::VoiceAssistantAudio {
                data: vec![],
                end: true,
                data2: vec![],
            })
            .await
            .unwrap();

        // Wait until client verified VoiceStop(false) kept voice_run_active == true
        abort_gate_srv.notified().await;

        // 3. VoiceAssistantRequest { start: false } -> VoiceStop(true), must RESET voice_run_active = false
        writer
            .write_message(&proto::VoiceAssistantRequest {
                start: false,
                ..Default::default()
            })
            .await
            .unwrap();

        // 4. Subsequent announce() + send_run_end() must NOT emit any spurious VOICE_ASSISTANT_RUN_END
        let ann_pkt = reader.read_packet().await.unwrap();
        assert_eq!(ann_pkt.msg_type, MSG_VOICE_ASSISTANT_ANNOUNCE_REQUEST);
        let spurious = tokio::time::timeout(Duration::from_millis(80), reader.read_packet()).await;
        assert!(
            spurious.is_err(),
            "must NOT send RUN_END after VoiceStop(true) already closed the run"
        );
        writer
            .write_message(&proto::VoiceAssistantAnnounceFinished { success: true })
            .await
            .unwrap();

        let next_pkt = reader.read_packet().await.unwrap();
        assert_eq!(
            next_pkt.msg_type,
            engram_esphome::MSG_DISCONNECT_REQUEST,
            "send_run_end() after VoiceStop(true) must be a no-op"
        );
    });

    let (handler, events, _notify) = TestHandler::new();
    let client = EspHomeClient::new(
        EspHomeClientConfig {
            host: "127.0.0.1".into(),
            port,
            reconnect_min_sec: 0.1,
            reconnect_max_sec: 0.5,
            keepalive_interval_sec: 30.0,
            ..Default::default()
        },
        handler,
    );
    client.start().await;

    // Wait for VoiceStop(false) from audio.end = true
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if events.lock().await.voice_stops.contains(&false) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        client.is_voice_run_active(),
        "VoiceStop(false) from audio.end must preserve voice_run_active == true"
    );

    // Release server to send VoiceAssistantRequest { start: false } -> VoiceStop(true)
    abort_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if events.lock().await.voice_stops.contains(&true) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        !client.is_voice_run_active(),
        "VoiceStop(true) from start=false must reset voice_run_active to false"
    );

    // Neither announce() nor send_run_end() should emit a spurious RUN_END now
    let ok = client
        .announce(
            "http://192.0.2.10:18095/tts/after-abort.wav",
            "Отменено",
            false,
            Duration::from_secs(3),
        )
        .await
        .unwrap();
    assert!(ok);
    client.send_run_end().await.unwrap();

    client.stop().await;
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .unwrap()
        .unwrap();
}
