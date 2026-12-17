use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use engram_core::config::{AppConfig, MediaConfig, SecretString};
use engram_core::http_server::EngramHttpServer;
use engram_core::media_client::MediaClient;
use engram_core::state::StateStore;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

#[derive(Default)]
struct MockMaState {
    setup_completed: bool,
    onboard_completed: bool,
    expected_auth_path: Option<std::path::PathBuf>,
    auth_file_existed_at_onboard: bool,
    auth_file_mode_0600_at_onboard: bool,
    force_login_500: bool,
    username: String,
    password: String,
    valid_token: String,
    setup_calls: usize,
    login_calls: usize,
    api_calls: usize,
    volume: i32,
    playback_state: String,
    sendspin_ips: Vec<String>,
    sendspin_value_wrapper: bool,
    radiobrowser_enabled: bool,
    fail_provider_calls: bool,
    provider_get_calls: usize,
    provider_save_calls: usize,
    providers_list_calls: usize,
    provider_setup_calls: usize,
}

async fn spawn_mock_ma(state: Arc<Mutex<MockMaState>>) -> String {
    let app = Router::new()
        .route("/setup", post(mock_setup))
        .route("/auth/login", post(mock_login))
        .route("/auth/me", get(mock_auth_me))
        .route("/api", post(mock_api))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn mock_setup(
    State(st): State<Arc<Mutex<MockMaState>>>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let mut s = st.lock().await;
    s.setup_calls += 1;
    if s.setup_completed {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Setup already completed" })),
        );
    }
    s.setup_completed = true;
    s.username = body["username"].as_str().unwrap_or("").to_string();
    s.password = body["password"].as_str().unwrap_or("").to_string();
    s.valid_token = "tok_initial_1".to_string();
    (
        StatusCode::OK,
        Json(json!({ "success": true, "token": s.valid_token })),
    )
}

async fn mock_login(
    State(st): State<Arc<Mutex<MockMaState>>>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let mut s = st.lock().await;
    s.login_calls += 1;
    if s.force_login_500 {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Upstream error" })),
        );
    }
    if !s.setup_completed {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Setup required" })),
        );
    }
    let user = body["credentials"]["username"].as_str().unwrap_or("");
    let pass = body["credentials"]["password"].as_str().unwrap_or("");
    if user == s.username && pass == s.password {
        let next_tok = format!("tok_refreshed_{}", s.login_calls);
        s.valid_token = next_tok.clone();
        (
            StatusCode::OK,
            Json(json!({ "success": true, "token": next_tok })),
        )
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Invalid credentials" })),
        )
    }
}

async fn mock_auth_me(
    State(st): State<Arc<Mutex<MockMaState>>>,
    headers: HeaderMap,
) -> StatusCode {
    let s = st.lock().await;
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !s.valid_token.is_empty() && auth == format!("Bearer {}", s.valid_token) {
        StatusCode::OK
    } else {
        StatusCode::UNAUTHORIZED
    }
}

async fn mock_api(
    State(st): State<Arc<Mutex<MockMaState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let mut s = st.lock().await;
    s.api_calls += 1;
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if s.valid_token.is_empty() || auth != format!("Bearer {}", s.valid_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Unauthorized" })),
        );
    }
    let cmd = body["command"].as_str().unwrap_or("");
    match cmd {
        "config/onboard_complete" => {
            if let Some(path) = s.expected_auth_path.clone() {
                s.auth_file_existed_at_onboard = path.is_file();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    s.auth_file_mode_0600_at_onboard = std::fs::metadata(&path)
                        .map(|m| (m.permissions().mode() & 0o777) == 0o600)
                        .unwrap_or(false);
                }
            }
            s.onboard_completed = true;
            (StatusCode::OK, Json(json!({ "result": true })))
        }
        "players/all" => (
            StatusCode::OK,
            Json(json!({
                "result": [{
                    "player_id": "station_1",
                    "display_name": "Яндекс Станция 2",
                    "available": true,
                    "state": if s.playback_state.is_empty() { "idle" } else { &s.playback_state },
                    "provider": "sendspin",
                    "volume_level": s.volume,
                    "current_media": { "title": "Test Track", "artist": "Test Artist" }
                }]
            })),
        ),
        "players/cmd/play" => {
            s.playback_state = "playing".to_string();
            (StatusCode::OK, Json(json!({ "result": true })))
        }
        "players/cmd/pause" => {
            s.playback_state = "paused".to_string();
            (StatusCode::OK, Json(json!({ "result": true })))
        }
        "players/cmd/volume_set" => {
            s.volume = body["args"]["volume_level"].as_i64().unwrap_or(40) as i32;
            (StatusCode::OK, Json(json!({ "result": true })))
        }
        "config/providers/get" => {
            if s.fail_provider_calls {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "Transient provider error" })),
                );
            }
            s.provider_get_calls += 1;
            let field = if s.sendspin_value_wrapper {
                json!({ "value": s.sendspin_ips })
            } else {
                json!(s.sendspin_ips)
            };
            (
                StatusCode::OK,
                Json(json!({
                    "result": {
                        "domain": "sendspin",
                        "instance_id": "sendspin",
                        "values": {
                            "manual_discovery_ip_addresses": field
                        }
                    }
                })),
            )
        }
        "config/providers/save" => {
            if s.fail_provider_calls {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "Transient save error" })),
                );
            }
            s.provider_save_calls += 1;
            if let Some(arr) = body["args"]["values"]["manual_discovery_ip_addresses"].as_array() {
                s.sendspin_ips = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect();
            }
            (StatusCode::OK, Json(json!({ "result": true })))
        }
        "config/providers" => {
            if s.fail_provider_calls {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "Transient list error" })),
                );
            }
            s.providers_list_calls += 1;
            let mut list = vec![json!({ "domain": "sendspin", "instance_id": "sendspin" })];
            if s.radiobrowser_enabled {
                list.push(json!({ "domain": "radiobrowser", "instance_id": "radiobrowser" }));
            }
            (StatusCode::OK, Json(json!({ "result": list })))
        }
        "config/providers/setup" => {
            if s.fail_provider_calls {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "Transient setup error" })),
                );
            }
            s.provider_setup_calls += 1;
            if body["args"]["provider_domain"].as_str() == Some("radiobrowser") {
                s.radiobrowser_enabled = true;
            }
            (StatusCode::OK, Json(json!({ "result": true })))
        }
        _ => (StatusCode::OK, Json(json!({ "result": true }))),
    }
}

#[tokio::test]
async fn ma_auto_bootstrap_saves_0600_and_onboards() {
    let tmp = tempfile::tempdir().unwrap();
    let auth_path = tmp.path().join("ma_auth.json");
    let ma_state = Arc::new(Mutex::new(MockMaState {
        volume: 35,
        expected_auth_path: Some(auth_path.clone()),
        ..Default::default()
    }));
    let ma_url = spawn_mock_ma(Arc::clone(&ma_state)).await;

    let cfg = MediaConfig {
        music_assistant_url: ma_url,
        music_assistant_auth_file: auth_path.clone(),
        ..Default::default()
    };
    let mc = MediaClient::new(&cfg).unwrap();

    let (ok, detail) = mc.probe_music_assistant().await;
    assert!(ok, "probe should succeed after auto-bootstrap: {detail}");
    assert_eq!(detail, "connected");
    assert!(auth_path.is_file());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&auth_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "ma_auth.json must have 0600 permissions");
    }

    let s = ma_state.lock().await;
    assert_eq!(s.setup_calls, 1);
    assert!(s.onboard_completed);
    assert!(
        s.auth_file_existed_at_onboard,
        "ma_auth.json must already exist on disk before config/onboard_complete"
    );
    #[cfg(unix)]
    assert!(
        s.auth_file_mode_0600_at_onboard,
        "ma_auth.json must already have 0600 permissions before config/onboard_complete"
    );
    assert_eq!(s.username, "engram");
    assert!(s.password.len() >= 8);
}

#[tokio::test]
async fn ma_perpetual_refresh_on_401_in_probe_and_command() {
    let ma_state = Arc::new(Mutex::new(MockMaState {
        volume: 40,
        ..Default::default()
    }));
    let ma_url = spawn_mock_ma(Arc::clone(&ma_state)).await;
    let tmp = tempfile::tempdir().unwrap();
    let auth_path = tmp.path().join("ma_auth.json");

    let cfg = MediaConfig {
        music_assistant_url: ma_url,
        music_assistant_auth_file: auth_path.clone(),
        ..Default::default()
    };
    let mc = MediaClient::new(&cfg).unwrap();
    let (ok, _) = mc.probe_music_assistant().await;
    assert!(ok);

    // Expire token on server -> probe should auto-refresh via /auth/login
    ma_state.lock().await.valid_token = "expired_on_server".to_string();
    let (ok2, detail2) = mc.probe_music_assistant().await;
    assert!(ok2, "probe should recover via /auth/login: {detail2}");
    assert_eq!(ma_state.lock().await.login_calls, 1);

    // Expire token again -> ma_command (control) should auto-refresh and retry once
    ma_state.lock().await.valid_token = "expired_again".to_string();
    let controlled = mc.control("resume", None).await;
    assert!(controlled, "control should auto-refresh on 401 and succeed");
    assert_eq!(ma_state.lock().await.login_calls, 2);
}

#[tokio::test]
async fn ma_already_configured_enters_login_required_backoff_and_connect_clears_it() {
    let ma_state = Arc::new(Mutex::new(MockMaState {
        setup_completed: true,
        username: "admin".to_string(),
        password: "secret-password".to_string(),
        valid_token: "existing_tok".to_string(),
        ..Default::default()
    }));
    let ma_url = spawn_mock_ma(Arc::clone(&ma_state)).await;
    let tmp = tempfile::tempdir().unwrap();
    let auth_path = tmp.path().join("ma_auth.json");

    let cfg = MediaConfig {
        music_assistant_url: ma_url,
        music_assistant_auth_file: auth_path.clone(),
        ..Default::default()
    };
    let mc = MediaClient::new(&cfg).unwrap();

    // First probe tries /setup -> 400 -> enters login_required backoff
    let (ok1, detail1) = mc.probe_music_assistant().await;
    assert!(!ok1);
    assert!(detail1.contains("login required"));
    assert_eq!(ma_state.lock().await.setup_calls, 1);

    // Second probe must NOT spam /setup again while in login_required backoff
    let (ok2, _) = mc.probe_music_assistant().await;
    assert!(!ok2);
    assert_eq!(ma_state.lock().await.setup_calls, 1);

    // Manual connect_with_credentials succeeds and clears backoff
    mc.connect_with_credentials("admin", "secret-password")
        .await
        .unwrap();
    let (ok3, detail3) = mc.probe_music_assistant().await;
    assert!(ok3, "probe should succeed after manual connect: {detail3}");
}

#[tokio::test]
async fn http_server_media_control_auth_and_validation() {
    let ma_state = Arc::new(Mutex::new(MockMaState {
        volume: 50,
        ..Default::default()
    }));
    let ma_url = spawn_mock_ma(Arc::clone(&ma_state)).await;
    let tmp = tempfile::tempdir().unwrap();
    let auth_path = tmp.path().join("ma_auth.json");

    let mut cfg = AppConfig::load_from_map(&HashMap::new());
    cfg.server.port = 0;
    cfg.server.admin_port = 0;
    cfg.server.admin_token = SecretString::secret("top-secret-admin");
    cfg.media.music_assistant_url = ma_url;
    cfg.media.music_assistant_auth_file = auth_path;

    let store = StateStore::new(false);
    let mc = Arc::new(MediaClient::new(&cfg.media).unwrap());
    let (ok, _) = mc.probe_music_assistant().await;
    assert!(ok);

    let srv = EngramHttpServer::new(cfg, store);
    srv.set_media_client(Arc::clone(&mc)).await;
    srv.start().await.unwrap();
    let base = format!("http://127.0.0.1:{}", srv.admin_bound_port());
    let http = reqwest::Client::new();

    // Missing Bearer token -> 401
    let unauth = http
        .post(format!("{base}/api/media/control"))
        .json(&json!({ "action": "resume" }))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Invalid volume -> 400
    let bad_vol = http
        .post(format!("{base}/api/media/control"))
        .bearer_auth("top-secret-admin")
        .json(&json!({ "action": "volume", "volume": 150 }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_vol.status(), StatusCode::BAD_REQUEST);

    // Valid volume -> 200 and updates StateStore media slice
    let ok_vol = http
        .post(format!("{base}/api/media/control"))
        .bearer_auth("top-secret-admin")
        .json(&json!({ "action": "volume", "volume": 65 }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_vol.status(), StatusCode::OK);
    let body: Value = ok_vol.json().await.unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["media"]["volume"], 65);
    assert_eq!(ma_state.lock().await.volume, 65);

    // Refresh endpoint returns token
    let refresh = http
        .post(format!("{base}/api/media/music-assistant/refresh"))
        .bearer_auth("top-secret-admin")
        .json(&json!({ "force": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(refresh.status(), StatusCode::OK);
    let ref_body: Value = refresh.json().await.unwrap();
    assert_eq!(ref_body["ok"], true);
    assert!(!ref_body["token"].as_str().unwrap_or("").is_empty());

    srv.stop().await;
}

#[tokio::test]
async fn http_server_ma_connect_error_statuses() {
    let ma_state = Arc::new(Mutex::new(MockMaState {
        setup_completed: true,
        username: "admin".to_string(),
        password: "secret".to_string(),
        valid_token: "tok".to_string(),
        ..Default::default()
    }));
    let ma_url = spawn_mock_ma(Arc::clone(&ma_state)).await;
    let tmp = tempfile::tempdir().unwrap();

    let mut cfg = AppConfig::load_from_map(&HashMap::new());
    cfg.server.port = 0;
    cfg.server.admin_port = 0;
    cfg.server.admin_token = SecretString::secret("top-secret-admin");
    cfg.media.music_assistant_url = ma_url;
    cfg.media.music_assistant_auth_file = tmp.path().join("ma_auth.json");

    let store = StateStore::new(false);
    let mc = Arc::new(MediaClient::new(&cfg.media).unwrap());
    let srv = EngramHttpServer::new(cfg, store);
    srv.set_media_client(Arc::clone(&mc)).await;
    srv.start().await.unwrap();
    let base = format!("http://127.0.0.1:{}", srv.admin_bound_port());
    let http = reqwest::Client::new();

    // 1. Invalid credentials -> 401 Unauthorized
    let bad_creds = http
        .post(format!("{base}/api/media/music-assistant/connect"))
        .bearer_auth("top-secret-admin")
        .json(&json!({ "username": "admin", "password": "wrong" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_creds.status(), StatusCode::UNAUTHORIZED);

    // 2. MA returns 500 -> 502 Bad Gateway
    ma_state.lock().await.force_login_500 = true;
    let ma_500 = http
        .post(format!("{base}/api/media/music-assistant/connect"))
        .bearer_auth("top-secret-admin")
        .json(&json!({ "username": "admin", "password": "secret" }))
        .send()
        .await
        .unwrap();
    assert_eq!(ma_500.status(), StatusCode::BAD_GATEWAY);
    srv.stop().await;

    // 3. MA unreachable -> 502 Bad Gateway
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);

    let mut unreachable_cfg = AppConfig::load_from_map(&HashMap::new());
    unreachable_cfg.server.port = 0;
    unreachable_cfg.server.admin_port = 0;
    unreachable_cfg.server.admin_token = SecretString::secret("top-secret-admin");
    unreachable_cfg.media.music_assistant_url = format!("http://127.0.0.1:{dead_port}");
    unreachable_cfg.media.music_assistant_auth_file = tmp.path().join("ma_auth_2.json");

    let store2 = StateStore::new(false);
    let mc2 = Arc::new(MediaClient::new(&unreachable_cfg.media).unwrap());
    let srv2 = EngramHttpServer::new(unreachable_cfg, store2);
    srv2.set_media_client(Arc::clone(&mc2)).await;
    srv2.start().await.unwrap();
    let base2 = format!("http://127.0.0.1:{}", srv2.admin_bound_port());

    let unreachable = http
        .post(format!("{base2}/api/media/music-assistant/connect"))
        .bearer_auth("top-secret-admin")
        .json(&json!({ "username": "admin", "password": "secret" }))
        .send()
        .await
        .unwrap();
    assert_eq!(unreachable.status(), StatusCode::BAD_GATEWAY);
    srv2.stop().await;
}

#[tokio::test]
async fn ensure_station_and_default_providers_appends_ip_and_enables_radiobrowser() {
    let ma_state = Arc::new(Mutex::new(MockMaState {
        setup_completed: true,
        valid_token: "tok".to_string(),
        sendspin_ips: vec!["192.0.2.10".to_string()],
        sendspin_value_wrapper: true,
        radiobrowser_enabled: false,
        ..Default::default()
    }));
    let ma_url = spawn_mock_ma(Arc::clone(&ma_state)).await;
    let tmp = tempfile::tempdir().unwrap();

    let cfg = MediaConfig {
        music_assistant_url: ma_url,
        music_assistant_token: SecretString::secret("tok"),
        music_assistant_auth_file: tmp.path().join("ma_auth.json"),
        ..Default::default()
    };
    let mc = MediaClient::new(&cfg).unwrap();

    mc.ensure_station_and_default_providers("192.0.2.240").await;

    {
        let st = ma_state.lock().await;
        assert_eq!(
            st.sendspin_ips,
            vec!["192.0.2.10".to_string(), "192.0.2.240".to_string()]
        );
        assert!(st.radiobrowser_enabled);
        assert_eq!(st.provider_get_calls, 1);
        assert_eq!(st.provider_save_calls, 1);
        assert_eq!(st.providers_list_calls, 1);
        assert_eq!(st.provider_setup_calls, 1);
    }

    // Second call after success performs zero additional provider API calls.
    mc.ensure_station_and_default_providers("192.0.2.240").await;
    let st = ma_state.lock().await;
    assert_eq!(st.provider_get_calls, 1);
    assert_eq!(st.provider_save_calls, 1);
    assert_eq!(st.providers_list_calls, 1);
    assert_eq!(st.provider_setup_calls, 1);
}

#[tokio::test]
async fn ensure_station_and_default_providers_skips_save_and_setup_when_already_configured() {
    let ma_state = Arc::new(Mutex::new(MockMaState {
        setup_completed: true,
        valid_token: "tok".to_string(),
        sendspin_ips: vec!["192.0.2.240".to_string()],
        sendspin_value_wrapper: false,
        radiobrowser_enabled: true,
        ..Default::default()
    }));
    let ma_url = spawn_mock_ma(Arc::clone(&ma_state)).await;
    let tmp = tempfile::tempdir().unwrap();

    let cfg = MediaConfig {
        music_assistant_url: ma_url,
        music_assistant_token: SecretString::secret("tok"),
        music_assistant_auth_file: tmp.path().join("ma_auth.json"),
        ..Default::default()
    };
    let mc = MediaClient::new(&cfg).unwrap();

    mc.ensure_station_and_default_providers("192.0.2.240").await;

    let st = ma_state.lock().await;
    assert_eq!(st.provider_get_calls, 1);
    assert_eq!(st.provider_save_calls, 0);
    assert_eq!(st.providers_list_calls, 1);
    assert_eq!(st.provider_setup_calls, 0);
}

#[tokio::test]
async fn ensure_station_and_default_providers_retries_after_transient_failure() {
    let ma_state = Arc::new(Mutex::new(MockMaState {
        setup_completed: true,
        valid_token: "tok".to_string(),
        fail_provider_calls: true,
        ..Default::default()
    }));
    let ma_url = spawn_mock_ma(Arc::clone(&ma_state)).await;
    let tmp = tempfile::tempdir().unwrap();

    let cfg = MediaConfig {
        music_assistant_url: ma_url,
        music_assistant_token: SecretString::secret("tok"),
        music_assistant_auth_file: tmp.path().join("ma_auth.json"),
        ..Default::default()
    };
    let mc = MediaClient::new(&cfg).unwrap();

    // First call hits 500s: must return cleanly and leave guard unset.
    mc.ensure_station_and_default_providers("192.0.2.240").await;
    {
        let mut st = ma_state.lock().await;
        assert!(!st.radiobrowser_enabled);
        assert!(st.sendspin_ips.is_empty());
        st.fail_provider_calls = false;
    }

    // Subsequent call retries and succeeds cleanly.
    mc.ensure_station_and_default_providers("192.0.2.240").await;
    {
        let st = ma_state.lock().await;
        assert_eq!(st.sendspin_ips, vec!["192.0.2.240".to_string()]);
        assert!(st.radiobrowser_enabled);
        assert_eq!(st.provider_save_calls, 1);
        assert_eq!(st.provider_setup_calls, 1);
    }

    // Third call is now cached and performs zero extra calls.
    mc.ensure_station_and_default_providers("192.0.2.240").await;
    let st = ma_state.lock().await;
    assert_eq!(st.provider_get_calls, 1);
    assert_eq!(st.provider_save_calls, 1);
    assert_eq!(st.providers_list_calls, 1);
    assert_eq!(st.provider_setup_calls, 1);
}
