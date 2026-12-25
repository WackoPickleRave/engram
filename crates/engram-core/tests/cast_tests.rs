use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use axum::routing::{get, post};
use axum::{Json, Router};
use engram_core::cast::{
    constant_time_eq, generate_session_token, is_valid_cast_hls_filename, validate_rfc1918_cidr24,
    validate_rfc1918_ipv4, BindCastDeviceInput, CastAudioOutput, CastStore, UnifiedStreamSettings,
};
use engram_core::config::{AppConfig, SecretString};
use engram_core::skills::{ensure_skills_symlink, seed_skills_dir, sync_to_opencode_home};
use engram_core::http_server::EngramHttpServer;
use engram_core::state::StateStore;
use serde_json::{json, Value};
use tempfile::tempdir;
use tokio::net::TcpListener;

#[test]
fn cast_store_persists_0600_and_resolves_devices() {
    let dir = tempdir().unwrap();
    let cast_path = dir.path().join("browser_cast.json");
    let store = CastStore::load_or_default(cast_path.clone());

    let dev1 = store
        .upsert_device(BindCastDeviceInput {
            id: None,
            name: "Гостиная ТВ".to_string(),
            aliases: vec!["телевизор".to_string(), "зал".to_string()],
            host: "192.168.1.50".to_string(),
            port: Some(8009),
            uuid: Some("uuid-1".to_string()),
            model: Some("Chromecast".to_string()),
            is_default: Some(true),
        })
        .unwrap();
    assert!(dev1.is_default);
    assert!(cast_path.is_file());

    #[cfg(unix)]
    {
        let mode = fs::metadata(&cast_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Reload from disk and verify resolution by id, name, alias (case-insensitive), and default
    let reloaded = CastStore::load_or_default(cast_path);
    assert_eq!(reloaded.devices().len(), 1);
    assert_eq!(reloaded.resolve_target_device(None, None).unwrap().host, "192.168.1.50");
    assert_eq!(
        reloaded.resolve_target_device(Some("ЗАЛ"), None).unwrap().id,
        dev1.id
    );
    assert_eq!(
        reloaded
            .resolve_target_device(Some("гостиная тв"), None)
            .unwrap()
            .id,
        dev1.id
    );
    assert!(reloaded.remove_device(&dev1.id).unwrap());
    assert!(reloaded.devices().is_empty());
}

#[test]
fn cast_audio_output_defaults_and_legacy_json_compat() {
    let dir = tempdir().unwrap();
    let cast_path = dir.path().join("browser_cast.json");

    // Legacy JSON without audio_output field
    fs::write(
        &cast_path,
        r#"{
  "stream_settings": {
    "resolution": "720p",
    "fps": 60,
    "latency_preset": "compatible",
    "transport": "hls",
    "silent_audio_fallback": true
  },
  "devices": []
}"#,
    )
    .unwrap();

    let store = CastStore::load_or_default(cast_path.clone());
    let loaded = store.stream_settings();
    assert_eq!(loaded.audio_output, CastAudioOutput::Station);
    assert!(loaded.silent_audio_fallback);
    assert_eq!(loaded.fps, 60);

    // Default UnifiedStreamSettings uses Station
    assert_eq!(UnifiedStreamSettings::default().audio_output, CastAudioOutput::Station);

    // Switch to Cast and persist
    let mut next = loaded;
    next.audio_output = CastAudioOutput::from_str_opt("cast").unwrap();
    store.update_stream_settings(next).unwrap();

    let reloaded = CastStore::load_or_default(cast_path);
    assert_eq!(reloaded.stream_settings().audio_output, CastAudioOutput::Cast);
}

#[test]
fn ssrf_and_token_validation_rules() {
    assert!(validate_rfc1918_ipv4("10.1.2.3").is_ok());
    assert!(validate_rfc1918_ipv4("172.16.0.10").is_ok());
    assert!(validate_rfc1918_ipv4("192.168.50.25").is_ok());

    for bad in [
        "127.0.0.1",
        "169.254.169.254",
        "0.0.0.0",
        "8.8.8.8",
        "172.32.0.1",
        "http://192.168.1.1",
        "localhost",
    ] {
        assert!(validate_rfc1918_ipv4(bad).is_err(), "expected {bad} to be rejected");
    }

    assert_eq!(validate_rfc1918_cidr24("192.168.1.55/24").unwrap(), "192.168.1.0/24");
    assert!(validate_rfc1918_cidr24("8.8.8.0/24").is_err());

    let tok = generate_session_token();
    assert_eq!(tok.len(), 64);
    assert!(constant_time_eq(&tok, &tok));
    assert!(!constant_time_eq(&tok, "wrong"));

    assert!(is_valid_cast_hls_filename("index.m3u8"));
    assert!(is_valid_cast_hls_filename("seg_00001.ts"));
    assert!(!is_valid_cast_hls_filename("../etc/passwd"));
    assert!(!is_valid_cast_hls_filename("a/b.m3u8"));
    assert!(!is_valid_cast_hls_filename("evil.exe"));
}

#[tokio::test]
async fn cast_http_endpoints_and_token_gated_public_proxy() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let last_media_url = Arc::new(Mutex::new(String::new()));
    let stream_hits = Arc::new(AtomicUsize::new(0));
    let url_capture = Arc::clone(&last_media_url);
    let hits_capture = Arc::clone(&stream_hits);

    // Mock browser-audio-bridge
    let bridge_app = Router::new()
        .route(
            "/cast/start",
            post(move |Json(body): Json<Value>| {
                let u = Arc::clone(&url_capture);
                async move {
                    if let Some(m) = body.get("media_url").and_then(|v| v.as_str()) {
                        *u.lock().unwrap() = m.to_string();
                    }
                    Json(json!({ "ok": true, "active": true }))
                }
            }),
        )
        .route(
            "/cast/stop",
            post(|| async { Json(json!({ "ok": true, "active": false })) }),
        )
        .route(
            "/cast/status",
            get(|| async { Json(json!({ "ok": true, "active": true })) }),
        )
        .route(
            "/cast/stream.mp4",
            get(move || {
                let h = Arc::clone(&hits_capture);
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    "FAKE_MP4_BYTES"
                }
            }),
        )
        .route("/cast/hls/{file}", get(|| async { "#EXTM3U\n" }));

    let bridge_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bridge_addr = bridge_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(bridge_listener, bridge_app).await.unwrap();
    });

    let dir = tempdir().unwrap();
    let mut cfg = AppConfig::default();
    cfg.server.host = "127.0.0.1".to_string();
    cfg.server.port = 0;
    cfg.server.admin_host = "127.0.0.1".to_string();
    cfg.server.admin_port = 0;
    cfg.server.admin_token = SecretString::secret("admin-tok");
    cfg.server.announce_public_host = "192.168.1.10".to_string();
    cfg.server.announce_public_port = 18095;
    cfg.media.browser_bridge_url = format!("http://{bridge_addr}");
    cfg.media.browser_cast_file = dir.path().join("browser_cast.json");

    let srv = EngramHttpServer::new(cfg, StateStore::new(false));
    srv.start().await.unwrap();
    let admin_base = format!("http://127.0.0.1:{}", srv.admin_bound_port());
    let pub_base = format!("http://127.0.0.1:{}", srv.tts_bound_port());

    let client = reqwest::Client::new();

    // Bind device (rejects 127.0.0.1)
    let bad_bind = client
        .post(format!("{admin_base}/api/cast/devices"))
        .bearer_auth("admin-tok")
        .json(&json!({ "host": "127.0.0.1", "name": "Bad" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_bind.status(), 400);

    let ok_bind = client
        .post(format!("{admin_base}/api/cast/devices"))
        .bearer_auth("admin-tok")
        .json(&json!({ "host": "192.168.1.50", "name": "Living Room", "is_default": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_bind.status(), 200);

    // Start cast
    let start_resp = client
        .post(format!("{admin_base}/api/cast/start"))
        .bearer_auth("admin-tok")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(start_resp.status(), 200);

    // Wrong token on :8095 -> 404
    let wrong_pub = client
        .get(format!("{pub_base}/cast/deadbeef/stream.mp4"))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_pub.status(), 404);

    // HEAD with valid active token returns 200 immediately WITHOUT opening upstream GET
    let media_url = last_media_url.lock().unwrap().clone();
    let token = media_url
        .split("/cast/")
        .nth(1)
        .and_then(|s| s.split('/').next())
        .unwrap()
        .to_string();
    let head_ok = client
        .head(format!("{pub_base}/cast/{token}/stream.mp4"))
        .send()
        .await
        .unwrap();
    assert_eq!(head_ok.status(), 200);
    assert_eq!(
        head_ok.headers().get("content-type").unwrap().to_str().unwrap(),
        "video/mp4"
    );
    assert_eq!(
        head_ok.headers().get("cache-control").unwrap().to_str().unwrap(),
        "no-store"
    );
    assert_eq!(stream_hits.load(Ordering::SeqCst), 0);

    // Path traversal on HLS -> 404
    let trav = client
        .get(format!("{pub_base}/cast/deadbeef/hls/..%2Fsecret.m3u8"))
        .send()
        .await
        .unwrap();
    assert_eq!(trav.status(), 404);

    // Stop cast -> invalidates token
    let stop_resp = client
        .post(format!("{admin_base}/api/cast/stop"))
        .bearer_auth("admin-tok")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(stop_resp.status(), 200);

    let head_after_stop = client
        .head(format!("{pub_base}/cast/{token}/stream.mp4"))
        .send()
        .await
        .unwrap();
    assert_eq!(head_after_stop.status(), 404);

    let state_json: Value = client
        .get(format!("{admin_base}/api/cast/state"))
        .bearer_auth("admin-tok")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(state_json["session"]["active"], false);

    srv.stop().await;
}

#[test]
fn browser_cast_skill_syncs_to_opencode_home_and_user_homes() {
    let dir = tempdir().unwrap();
    let tpl_root = dir.path().join("tpl");
    let tpl_dir = tpl_root.join("browser-cast");
    fs::create_dir_all(&tpl_dir).unwrap();
    let tpl_skill = tpl_dir.join("SKILL.md");
    fs::write(&tpl_skill, "# browser-cast\n").unwrap();

    let skills_dir = dir.path().join("skills");
    let home_dir = dir.path().join("home");
    let opencode_home = dir.path().join("opencode");
    let report = seed_skills_dir(&[tpl_root.as_path()], &skills_dir).unwrap();
    assert!(report.seeded_files.iter().any(|f| f == "browser-cast/SKILL.md"));
    ensure_skills_symlink(Some(&home_dir), &skills_dir).unwrap();
    sync_to_opencode_home(&opencode_home, &skills_dir).unwrap();
    assert!(skills_dir.join("browser-cast/SKILL.md").is_file());
    assert!(home_dir.join(".agents/skills/browser-cast/SKILL.md").is_file());
    assert!(opencode_home.join("skills/browser-cast/SKILL.md").is_file());
}

#[test]
fn cast_transport_auto_resolves_to_hls_and_cyrillic_remove_device() {
    use engram_core::cast::{CastLatencyPreset, CastTransport};

    assert_eq!(CastTransport::Auto.resolve(CastLatencyPreset::UltraLow), "hls");
    assert_eq!(CastTransport::Auto.resolve(CastLatencyPreset::Balanced), "hls");
    assert_eq!(CastTransport::Auto.resolve(CastLatencyPreset::Compatible), "hls");
    assert_eq!(CastTransport::Fmp4.resolve(CastLatencyPreset::UltraLow), "fmp4");
    assert_eq!(CastTransport::Hls.resolve(CastLatencyPreset::UltraLow), "hls");

    let dir = tempdir().unwrap();
    let cast_path = dir.path().join("browser_cast.json");
    let store = CastStore::load_or_default(cast_path);

    store
        .upsert_device(BindCastDeviceInput {
            id: None,
            name: "Кабинет".to_string(),
            aliases: vec!["Телевизор в кабинете".to_string()],
            host: "192.168.1.50".to_string(),
            port: Some(8009),
            uuid: None,
            model: None,
            is_default: Some(true),
        })
        .unwrap();
    assert_eq!(store.devices().len(), 1);
    assert!(store.remove_device("кабинет").unwrap());
    assert_eq!(store.devices().len(), 0);

    // Also match by Cyrillic alias case-insensitively
    store
        .upsert_device(BindCastDeviceInput {
            id: None,
            name: "Спальня".to_string(),
            aliases: vec!["ТВ Спальня".to_string()],
            host: "192.168.1.51".to_string(),
            port: Some(8009),
            uuid: None,
            model: None,
            is_default: Some(true),
        })
        .unwrap();
    assert!(store.remove_device("тв спальня").unwrap());
    assert_eq!(store.devices().len(), 0);
}

#[tokio::test]
async fn cast_cors_preflight_head_drop_guard_and_state_reconciliation() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    let hang_start = Arc::new(AtomicBool::new(false));
    let bridge_status_json = Arc::new(Mutex::new(json!({
        "ok": true,
        "active": true,
        "ffmpeg_running": true,
        "last_error": null,
    })));
    let last_media_url = Arc::new(Mutex::new(String::new()));

    let hang_clone = Arc::clone(&hang_start);
    let url_clone = Arc::clone(&last_media_url);
    let status_clone = Arc::clone(&bridge_status_json);

    let bridge_app = Router::new()
        .route(
            "/cast/start",
            post(move |Json(body): Json<Value>| {
                let hang = Arc::clone(&hang_clone);
                let u = Arc::clone(&url_clone);
                async move {
                    if hang.load(Ordering::SeqCst) {
                        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    }
                    if let Some(m) = body.get("media_url").and_then(|v| v.as_str()) {
                        *u.lock().unwrap() = m.to_string();
                    }
                    Json(json!({ "ok": true, "active": true, "ffmpeg_running": true }))
                }
            }),
        )
        .route(
            "/cast/stop",
            post(|| async { Json(json!({ "ok": true, "active": false })) }),
        )
        .route(
            "/cast/status",
            get(move || {
                let s = Arc::clone(&status_clone);
                async move { Json(s.lock().unwrap().clone()) }
            }),
        )
        .route(
            "/cast/hls/{file}",
            get(|| async {
                (
                    [
                        ("content-type", "application/vnd.apple.mpegurl"),
                        ("content-length", "8"),
                    ],
                    "#EXTM3U\n",
                )
            }),
        );

    let bridge_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bridge_addr = bridge_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(bridge_listener, bridge_app).await.unwrap();
    });

    let dir = tempdir().unwrap();
    let mut cfg = AppConfig::default();
    cfg.server.host = "127.0.0.1".to_string();
    cfg.server.port = 0;
    cfg.server.admin_host = "127.0.0.1".to_string();
    cfg.server.admin_port = 0;
    cfg.server.admin_token = SecretString::secret("admin-tok");
    cfg.server.announce_public_host = "192.168.1.10".to_string();
    cfg.server.announce_public_port = 18095;
    cfg.media.browser_bridge_url = format!("http://{bridge_addr}");
    cfg.media.browser_cast_file = dir.path().join("browser_cast.json");

    let srv = EngramHttpServer::new(cfg, StateStore::new(false));
    srv.start().await.unwrap();
    let admin_base = format!("http://127.0.0.1:{}", srv.admin_bound_port());
    let pub_base = format!("http://127.0.0.1:{}", srv.tts_bound_port());
    let client = reqwest::Client::new();

    // Bind device
    client
        .post(format!("{admin_base}/api/cast/devices"))
        .bearer_auth("admin-tok")
        .json(&json!({ "host": "192.168.1.50", "name": "Кабинет", "is_default": true }))
        .send()
        .await
        .unwrap();

    // 1) Drop-guard rollback: start hangs on bridge and client disconnects before response
    hang_start.store(true, Ordering::SeqCst);
    let timed = tokio::time::timeout(
        std::time::Duration::from_millis(120),
        client
            .post(format!("{admin_base}/api/cast/start"))
            .bearer_auth("admin-tok")
            .json(&json!({}))
            .send(),
    )
    .await;
    assert!(timed.is_err());
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let state_after_cancel: Value = client
        .get(format!("{admin_base}/api/cast/state"))
        .bearer_auth("admin-tok")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(state_after_cancel["session"]["active"], false);
    assert_eq!(
        state_after_cancel["session"]["last_error"],
        "cast_start_cancelled"
    );

    // 2) Normal start (defaults to HLS) + CORS OPTIONS/HEAD/GET
    hang_start.store(false, Ordering::SeqCst);
    let start_resp = client
        .post(format!("{admin_base}/api/cast/start"))
        .bearer_auth("admin-tok")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(start_resp.status(), 200);
    let start_json: Value = start_resp.json().await.unwrap();
    assert_eq!(start_json["session"]["transport"], "hls");

    let media_url = last_media_url.lock().unwrap().clone();
    let token = media_url
        .split("/cast/")
        .nth(1)
        .and_then(|s| s.split('/').next())
        .unwrap()
        .to_string();

    // OPTIONS preflight -> 204 + CORS
    let opt_hls = client
        .request(
            reqwest::Method::OPTIONS,
            format!("{pub_base}/cast/{token}/hls/index.m3u8"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(opt_hls.status(), 204);
    assert_eq!(
        opt_hls
            .headers()
            .get("access-control-allow-origin")
            .unwrap()
            .to_str()
            .unwrap(),
        "*"
    );
    assert_eq!(
        opt_hls
            .headers()
            .get("access-control-allow-methods")
            .unwrap()
            .to_str()
            .unwrap(),
        "GET, HEAD, OPTIONS"
    );

    // HEAD on HLS -> 200 + Content-Length + CORS + empty body
    let head_hls = client
        .head(format!("{pub_base}/cast/{token}/hls/index.m3u8"))
        .send()
        .await
        .unwrap();
    assert_eq!(head_hls.status(), 200);
    assert_eq!(
        head_hls
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap(),
        "application/vnd.apple.mpegurl"
    );
    assert_eq!(
        head_hls
            .headers()
            .get("content-length")
            .unwrap()
            .to_str()
            .unwrap(),
        "8"
    );
    assert_eq!(
        head_hls
            .headers()
            .get("access-control-allow-origin")
            .unwrap()
            .to_str()
            .unwrap(),
        "*"
    );

    // 404 error response also has CORS
    let err_mp4 = client
        .get(format!("{pub_base}/cast/wrongtok/stream.mp4"))
        .send()
        .await
        .unwrap();
    assert_eq!(err_mp4.status(), 404);
    assert_eq!(
        err_mp4
            .headers()
            .get("access-control-allow-origin")
            .unwrap()
            .to_str()
            .unwrap(),
        "*"
    );

    // 3) State reconciliation when bridge reports active=true but ffmpeg_running=false
    *bridge_status_json.lock().unwrap() = json!({
        "ok": true,
        "active": true,
        "ffmpeg_running": false,
        "last_error": "ffmpeg crashed",
    });
    let reconciled: Value = client
        .get(format!("{admin_base}/api/cast/state"))
        .bearer_auth("admin-tok")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reconciled["session"]["active"], false);
    assert_eq!(reconciled["session"]["last_error"], "ffmpeg crashed");

    srv.stop().await;
}

#[tokio::test]
async fn cast_state_does_not_wipe_session_while_start_in_flight() {
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;

    let start_entered = Arc::new(Notify::new());
    let release_start = Arc::new(Notify::new());
    let last_media_url = Arc::new(Mutex::new(String::new()));
    let bridge_status_json = Arc::new(Mutex::new(json!({
        "ok": true,
        "active": false,
        "ffmpeg_running": false,
        "last_error": null,
    })));

    let entered_clone = Arc::clone(&start_entered);
    let release_clone = Arc::clone(&release_start);
    let url_clone = Arc::clone(&last_media_url);
    let status_clone = Arc::clone(&bridge_status_json);

    let bridge_app = Router::new()
        .route(
            "/cast/start",
            post(move |Json(body): Json<Value>| {
                let entered = Arc::clone(&entered_clone);
                let release = Arc::clone(&release_clone);
                let u = Arc::clone(&url_clone);
                async move {
                    if let Some(m) = body.get("media_url").and_then(|v| v.as_str()) {
                        *u.lock().unwrap() = m.to_string();
                    }
                    entered.notify_one();
                    release.notified().await;
                    Json(json!({ "ok": true, "active": true, "ffmpeg_running": true }))
                }
            }),
        )
        .route(
            "/cast/stop",
            post(|| async { Json(json!({ "ok": true, "active": false })) }),
        )
        .route(
            "/cast/status",
            get(move || {
                let s = Arc::clone(&status_clone);
                async move { Json(s.lock().unwrap().clone()) }
            }),
        )
        .route(
            "/cast/hls/{file}",
            get(|| async {
                (
                    [("content-type", "application/vnd.apple.mpegurl")],
                    "#EXTM3U\n",
                )
            }),
        );

    let bridge_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bridge_addr = bridge_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(bridge_listener, bridge_app).await.unwrap();
    });

    let dir = tempdir().unwrap();
    let mut cfg = AppConfig::default();
    cfg.server.host = "127.0.0.1".to_string();
    cfg.server.port = 0;
    cfg.server.admin_host = "127.0.0.1".to_string();
    cfg.server.admin_port = 0;
    cfg.server.admin_token = SecretString::secret("admin-tok");
    cfg.server.announce_public_host = "192.168.1.10".to_string();
    cfg.server.announce_public_port = 18095;
    cfg.media.browser_bridge_url = format!("http://{bridge_addr}");
    cfg.media.browser_cast_file = dir.path().join("browser_cast.json");

    let srv = EngramHttpServer::new(cfg, StateStore::new(false));
    srv.start().await.unwrap();
    let admin_base = format!("http://127.0.0.1:{}", srv.admin_bound_port());
    let pub_base = format!("http://127.0.0.1:{}", srv.tts_bound_port());
    let client = reqwest::Client::new();

    client
        .post(format!("{admin_base}/api/cast/devices"))
        .bearer_auth("admin-tok")
        .json(&json!({ "host": "192.168.1.50", "name": "Кабинет", "is_default": true }))
        .send()
        .await
        .unwrap();

    // Spawn POST /api/cast/start in background; bridge holds it open
    let start_client = client.clone();
    let start_url = format!("{admin_base}/api/cast/start");
    let start_handle = tokio::spawn(async move {
        start_client
            .post(start_url)
            .bearer_auth("admin-tok")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
    });

    start_entered.notified().await;

    // 1) While start is in flight and bridge /cast/status reports inactive + dead ffmpeg,
    // GET /api/cast/state must NOT wipe session_token or fail the starting session.
    let state_during_start: Value = client
        .get(format!("{admin_base}/api/cast/state"))
        .bearer_auth("admin-tok")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(state_during_start["session"]["active"], true);
    assert!(state_during_start["session"]["last_error"].is_null());

    // Public stream token must still be valid (not wiped -> 200, not 404)
    let media_url = last_media_url.lock().unwrap().clone();
    let token = media_url
        .split("/cast/")
        .nth(1)
        .and_then(|s| s.split('/').next())
        .unwrap()
        .to_string();
    let head_during_start = client
        .head(format!("{pub_base}/cast/{token}/hls/index.m3u8"))
        .send()
        .await
        .unwrap();
    assert_eq!(head_during_start.status(), 200);

    // 2) Release /cast/start; once complete, a later GET /api/cast/state with dead ffmpeg DOES reconcile.
    release_start.notify_one();
    let start_resp = start_handle.await.unwrap();
    assert_eq!(start_resp.status(), 200);

    *bridge_status_json.lock().unwrap() = json!({
        "ok": true,
        "active": true,
        "ffmpeg_running": false,
        "last_error": "ffmpeg_died_after_start",
    });
    let state_after_start: Value = client
        .get(format!("{admin_base}/api/cast/state"))
        .bearer_auth("admin-tok")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(state_after_start["session"]["active"], false);
    assert_eq!(
        state_after_start["session"]["last_error"],
        "ffmpeg_died_after_start"
    );

    srv.stop().await;
}
