use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use engram_core::config::AppConfig;
use engram_core::http_server::EngramHttpServer;
use engram_core::pulsar_bridge::{LedControlError, LedController, LedPatch};
use engram_core::state::StateStore;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::Mutex;

struct StubLedController {
    state_store: StateStore,
    offline: bool,
    patches: Arc<Mutex<Vec<LedPatch>>>,
    deleted_effects: Arc<Mutex<Vec<String>>>,
}

impl StubLedController {
    fn new(state_store: StateStore, offline: bool, patches: Arc<Mutex<Vec<LedPatch>>>) -> Self {
        Self {
            state_store,
            offline,
            patches,
            deleted_effects: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl LedController for StubLedController {
    async fn apply_led_patch(&self, patch: &LedPatch) -> Result<(), LedControlError> {
        if self.offline {
            return Err(LedControlError::Offline);
        }
        self.patches.lock().await.push(patch.clone());
        self.state_store.update_station(|st| {
            st.led_panel.synced = true;
            st.led_panel.source = "live".to_string();
            if let Some(on) = patch.on {
                st.led_panel.on = on;
            }
            if let Some(b) = patch.brightness {
                st.led_panel.brightness = b;
            }
            if let Some(rgb) = patch.rgb {
                st.led_panel.rgb = rgb;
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
        Ok(())
    }

    async fn on_effect_deleted(&self, id: &str) {
        self.deleted_effects.lock().await.push(id.to_string());
    }
}

fn test_config(admin_token: &str) -> AppConfig {
    let mut env: HashMap<String, String> = HashMap::new();
    env.insert("ENGRAM_HOST".into(), "127.0.0.1".into());
    env.insert("ENGRAM_TTS_HTTP_PORT".into(), "0".into());
    env.insert("ENGRAM_ADMIN_HOST".into(), "127.0.0.1".into());
    env.insert("ENGRAM_ADMIN_HTTP_PORT".into(), "0".into());
    env.insert("ENGRAM_ADMIN_TOKEN".into(), admin_token.into());
    AppConfig::load_from_map(&env)
}

#[tokio::test]
async fn test_status_includes_led_panel_and_assets_isolation() {
    let cfg = test_config("secret-token");
    let store = StateStore::new(false);
    let server = EngramHttpServer::new(cfg, store.clone());
    server.start().await.unwrap();

    let admin_base = format!("http://127.0.0.1:{}", server.admin_bound_port());
    let tts_base = format!("http://127.0.0.1:{}", server.tts_bound_port());
    let client = reqwest::Client::new();

    // 1. /api/status includes station.led_panel
    let status: Value = client
        .get(format!("{admin_base}/api/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let led_panel = &status["station"]["led_panel"];
    assert!(led_panel.is_object(), "station.led_panel must exist");
    assert_eq!(led_panel["source"], "offline");
    assert_eq!(led_panel["synced"], false);
    assert!(led_panel["available_effects"].as_array().unwrap().len() >= 9);

    // 2. /assets/* serving (200 + Content-Type + path traversal rejection)
    for (file, ctype) in [
        ("styles.css", "text/css"),
        ("app.js", "application/javascript"),
    ] {
        let resp = client
            .get(format!("{admin_base}/assets/{file}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "asset {file} must return 200");
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(ct.contains(ctype), "unexpected content-type for {file}: {ct}");
    }

    let traversal = client
        .get(format!("{admin_base}/assets/..%2Fdashboard.html"))
        .send()
        .await
        .unwrap();
    assert_eq!(traversal.status(), 404);

    let unknown = client
        .get(format!("{admin_base}/assets/unknown.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);

    let dashboard_html = client
        .get(format!("{admin_base}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(dashboard_html.contains("id=\"root\""));
    assert!(dashboard_html.contains("/assets/app.js"));
    assert!(dashboard_html.contains("/assets/styles.css"));

    // 3. Strict LAN TTS (:8095) isolation: 404 on admin/LED/asset routes
    for path in [
        "/api/led/stream",
        "/api/station/led",
        "/assets/styles.css",
        "/assets/app.js",
        "/assets/led-renderer.js",
    ] {
        let resp = client
            .get(format!("{tts_base}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404, "TTS router must return 404 for {path}");
    }
    let tts_post = client
        .post(format!("{tts_base}/api/station/led"))
        .json(&json!({ "on": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(tts_post.status(), 404);

    server.stop().await;
}

#[tokio::test]
async fn test_led_sse_stream_initial_delta_and_demo() {
    let cfg = test_config("");
    let store = StateStore::new(false);
    let server = EngramHttpServer::new(cfg, store.clone());
    server.start().await.unwrap();
    let admin_base = format!("http://127.0.0.1:{}", server.admin_bound_port());
    let client = reqwest::Client::new();

    // 1. Live SSE stream: initial snapshot + live delta
    let resp = client
        .get(format!("{admin_base}/api/led/stream"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let mut stream = resp.bytes_stream();

    let first_chunk = tokio::time::timeout(Duration::from_secs(3), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let first_str = String::from_utf8_lossy(&first_chunk);
    assert!(first_str.contains("event: led_state"));
    assert!(first_str.contains("\"source\":\"offline\""));

    // Trigger state update
    store.update_station(|st| {
        st.led_panel.synced = true;
        st.led_panel.source = "live".to_string();
        st.led_panel.effect = "Plasma".to_string();
    });

    let delta_chunk = tokio::time::timeout(Duration::from_secs(3), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let delta_str = String::from_utf8_lossy(&delta_chunk);
    assert!(delta_str.contains("event: led_state"));
    assert!(delta_str.contains("\"effect\":\"Plasma\""));

    // 2. Demo SSE stream (?demo=degraded)
    let demo_resp = client
        .get(format!("{admin_base}/api/led/stream?demo=degraded"))
        .send()
        .await
        .unwrap();
    assert_eq!(demo_resp.status(), 200);
    let mut demo_stream = demo_resp.bytes_stream();
    let demo_chunk = tokio::time::timeout(Duration::from_secs(3), demo_stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let demo_str = String::from_utf8_lossy(&demo_chunk);
    assert!(demo_str.contains("\"source\":\"demo\""));

    server.stop().await;
}

#[tokio::test]
async fn test_post_station_led_validation_auth_offline_demo_and_dispatch() {
    let cfg = test_config("top-secret");
    let store = StateStore::new(false);
    let patches = Arc::new(Mutex::new(Vec::new()));
    let server = EngramHttpServer::new(cfg, store.clone());
    server.start().await.unwrap();
    let admin_base = format!("http://127.0.0.1:{}", server.admin_bound_port());
    let client = reqwest::Client::new();

    // 401 without Bearer token
    let unauth = client
        .post(format!("{admin_base}/api/station/led"))
        .json(&json!({ "on": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);

    // 409 in demo mode
    let demo_resp = client
        .post(format!("{admin_base}/api/station/led?demo=degraded"))
        .bearer_auth("top-secret")
        .json(&json!({ "on": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(demo_resp.status(), 409);

    // 400 validation errors
    for invalid_body in [
        json!({ "brightness": 1.5 }),
        json!({ "rgb": [1.0, -0.1, 0.0] }),
        json!({ "led_speed": 99.0 }),
        json!({ "effect": "NonExistentEffect" }),
        json!({ "music_visualization": "InvalidMode" }),
    ] {
        let bad = client
            .post(format!("{admin_base}/api/station/led"))
            .bearer_auth("top-secret")
            .json(&invalid_body)
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), 400, "expected 400 for {invalid_body}");
    }

    // 503 when offline (no controller or controller returns Offline)
    let offline_ctrl = Arc::new(StubLedController::new(
        store.clone(),
        true,
        Arc::clone(&patches),
    ));
    server.set_led_controller(offline_ctrl).await;
    let offline_resp = client
        .post(format!("{admin_base}/api/station/led"))
        .bearer_auth("top-secret")
        .json(&json!({ "on": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(offline_resp.status(), 503);

    // 200 command dispatch to stub
    let live_ctrl = Arc::new(StubLedController::new(
        store.clone(),
        false,
        Arc::clone(&patches),
    ));
    server.set_led_controller(live_ctrl).await;
    let ok_resp = client
        .post(format!("{admin_base}/api/station/led"))
        .bearer_auth("top-secret")
        .json(&json!({
            "on": true,
            "brightness": 0.65,
            "rgb": [0.2, 0.8, 0.9],
            "effect": "Radar",
            "led_speed": 1.75,
            "music_visualization": "Spectrum",
            "voice_indication": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), 200);
    let body: Value = ok_resp.json().await.unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["led_panel"]["effect"], "Radar");
    assert_eq!(body["led_panel"]["music_visualization"], "Spectrum");
    assert_eq!(body["led_panel"]["voice_indication"], false);

    let recorded = patches.lock().await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].effect.as_deref(), Some("Radar"));
    assert_eq!(recorded[0].led_speed, Some(1.75));

    // vars rejected cleanly with 400 when led_engine is unavailable or non-object
    for bad_vars in [
        json!({ "vars": "not-an-object" }),
        json!({ "vars": { "color": "#0088ff" } }),
    ] {
        let resp = client
            .post(format!("{admin_base}/api/station/led"))
            .bearer_auth("top-secret")
            .json(&bad_vars)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "expected 400 for {bad_vars}");
    }

    server.stop().await;
}

#[tokio::test]
async fn test_station_led_catalog_effects_and_vars_proxy_endpoints() {
    use axum::{
        extract::{Path as AxumPath, State as AxumState},
        http::StatusCode,
        routing::{get, put},
        Json as AxumJson, Router,
    };
    use tokio::net::TcpListener;

    struct MockCalibrator {
        runtime_effect: Mutex<String>,
        custom_effects: Mutex<HashMap<String, String>>,
        matrix_color: Mutex<String>,
        matrix_override: Mutex<bool>,
    }

    let cal = Arc::new(MockCalibrator {
        runtime_effect: Mutex::new("Matrix".to_string()),
        custom_effects: Mutex::new(HashMap::new()),
        matrix_color: Mutex::new("#00ff44".to_string()),
        matrix_override: Mutex::new(false),
    });

    let cal_app = Router::new()
        .route(
            "/led/catalog",
            get(|AxumState(c): AxumState<Arc<MockCalibrator>>| async move {
                let fx = c.runtime_effect.lock().await.clone();
                let color = c.matrix_color.lock().await.clone();
                let has_ov = *c.matrix_override.lock().await;
                let mut effects = vec![
                    json!({
                        "id": "None",
                        "builtin": true,
                        "meta": { "name": "Solid", "description": "" },
                        "schema": {},
                        "vars": {},
                        "has_override": false,
                        "source": "({ render() {} })"
                    }),
                    json!({
                        "id": "Matrix",
                        "builtin": true,
                        "meta": { "name": "Matrix", "description": "Falling rain" },
                        "schema": { "color": { "type": "color", "default": "#00ff44" } },
                        "vars": { "color": color },
                        "has_override": has_ov,
                        "source": "({ meta: { name: 'Matrix' }, render() {} })"
                    }),
                ];
                for (id, src) in c.custom_effects.lock().await.iter() {
                    effects.push(json!({
                        "id": id,
                        "builtin": false,
                        "meta": { "name": id, "description": "custom" },
                        "schema": {},
                        "vars": {},
                        "has_override": false,
                        "source": src
                    }));
                }
                AxumJson(json!({
                    "runtime": {
                        "version": 1,
                        "on": true,
                        "effect": fx,
                        "rgb": [1.0, 1.0, 1.0],
                        "led_speed": 1.0
                    },
                    "last_error": null,
                    "effects": effects
                }))
            }),
        )
        .route(
            "/led/effects/{id}",
            put(
                |AxumState(c): AxumState<Arc<MockCalibrator>>,
                 AxumPath(id): AxumPath<String>,
                 AxumJson(body): AxumJson<Value>| async move {
                    if id == "Matrix" || id == "None" {
                        return (
                            StatusCode::CONFLICT,
                            AxumJson(json!({ "error": "cannot overwrite built-in effect" })),
                        );
                    }
                    let src = body["source"].as_str().unwrap_or("").to_string();
                    if src.contains("UPSTREAM_413") {
                        return (
                            StatusCode::PAYLOAD_TOO_LARGE,
                            AxumJson(json!({ "error": "request body exceeds 65536 byte limit" })),
                        );
                    }
                    if src.contains("SYNTAX_ERROR") {
                        return (
                            StatusCode::BAD_REQUEST,
                            AxumJson(json!({ "error": "SyntaxError: bad js" })),
                        );
                    }
                    c.custom_effects.lock().await.insert(id.clone(), src.clone());
                    (
                        StatusCode::OK,
                        AxumJson(json!({
                            "id": id,
                            "builtin": false,
                            "meta": { "name": "Custom", "description": "custom" },
                            "schema": {},
                            "vars": {},
                            "has_override": false,
                            "source": src
                        })),
                    )
                },
            )
            .delete(
                |AxumState(c): AxumState<Arc<MockCalibrator>>, AxumPath(id): AxumPath<String>| async move {
                    if id == "Matrix" || id == "None" {
                        return (
                            StatusCode::CONFLICT,
                            AxumJson(json!({ "error": "cannot delete built-in effect" })),
                        );
                    }
                    if c.custom_effects.lock().await.remove(&id).is_none() {
                        return (
                            StatusCode::NOT_FOUND,
                            AxumJson(json!({ "error": "not found" })),
                        );
                    }
                    let mut active = c.runtime_effect.lock().await;
                    if *active == id {
                        *active = "None".to_string();
                    }
                    (
                        StatusCode::OK,
                        AxumJson(json!({
                            "ok": true,
                            "deleted": id,
                            "runtime": {
                                "version": 1,
                                "on": true,
                                "effect": active.clone(),
                                "rgb": [1.0, 1.0, 1.0],
                                "led_speed": 1.0,
                                "last_error": null
                            }
                        })),
                    )
                },
            ),
        )
        .route(
            "/led/effects/{id}/vars",
            put(
                |AxumState(c): AxumState<Arc<MockCalibrator>>,
                 AxumPath(id): AxumPath<String>,
                 AxumJson(body): AxumJson<Value>| async move {
                    if id != "Matrix" {
                        return (
                            StatusCode::NOT_FOUND,
                            AxumJson(json!({ "error": "effect not found" })),
                        );
                    }
                    let color = body["color"].as_str().unwrap_or("#00ff44").to_string();
                    *c.matrix_color.lock().await = color.clone();
                    *c.matrix_override.lock().await = true;
                    (
                        StatusCode::OK,
                        AxumJson(json!({
                            "id": id,
                            "vars": { "color": color },
                            "has_override": true
                        })),
                    )
                },
            )
            .delete(
                |AxumState(c): AxumState<Arc<MockCalibrator>>, AxumPath(id): AxumPath<String>| async move {
                    if id != "Matrix" {
                        return (
                            StatusCode::NOT_FOUND,
                            AxumJson(json!({ "error": "effect not found" })),
                        );
                    }
                    *c.matrix_color.lock().await = "#00ff44".to_string();
                    *c.matrix_override.lock().await = false;
                    (
                        StatusCode::OK,
                        AxumJson(json!({
                            "id": id,
                            "vars": { "color": "#00ff44" },
                            "has_override": false
                        })),
                    )
                },
            ),
        )
        .with_state(Arc::clone(&cal));

    let cal_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cal_addr = cal_listener.local_addr().unwrap();
    let cal_task = tokio::spawn(async move {
        let _ = axum::serve(cal_listener, cal_app).await;
    });

    let mut env: HashMap<String, String> = HashMap::new();
    env.insert("ENGRAM_HOST".into(), "127.0.0.1".into());
    env.insert("ENGRAM_TTS_HTTP_PORT".into(), "0".into());
    env.insert("ENGRAM_ADMIN_HOST".into(), "127.0.0.1".into());
    env.insert("ENGRAM_ADMIN_HTTP_PORT".into(), "0".into());
    env.insert("ENGRAM_ADMIN_TOKEN".into(), "led-secret".into());
    env.insert(
        "STATION_ROOM_CORRECTION_URL".into(),
        format!("http://{cal_addr}"),
    );
    let cfg = AppConfig::load_from_map(&env);
    let store = StateStore::new(false);
    let patches = Arc::new(Mutex::new(Vec::new()));
    let stub_ctrl = Arc::new(StubLedController::new(
        store.clone(),
        false,
        Arc::clone(&patches),
    ));
    let deleted_effects = Arc::clone(&stub_ctrl.deleted_effects);
    let server = EngramHttpServer::new(cfg, store.clone());
    server.set_led_controller(stub_ctrl).await;
    server.start().await.unwrap();

    let admin_base = format!("http://127.0.0.1:{}", server.admin_bound_port());
    let tts_base = format!("http://127.0.0.1:{}", server.tts_bound_port());
    let client = reqwest::Client::new();

    // 1. Auth enforced on ALL /api/station/led* endpoints + TTS isolation
    assert_eq!(
        client
            .get(format!("{admin_base}/api/station/led/catalog"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .put(format!("{admin_base}/api/station/led/effects/my_fx"))
            .json(&json!({ "source": "({render(){}})" }))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .delete(format!("{admin_base}/api/station/led/effects/my_fx"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .put(format!("{admin_base}/api/station/led/effects/Matrix/vars"))
            .json(&json!({ "color": "#112233" }))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .delete(format!("{admin_base}/api/station/led/effects/Matrix/vars"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    for tts_path in [
        "/api/station/led/catalog",
        "/api/station/led/effects/my_fx",
        "/api/station/led/effects/Matrix/vars",
    ] {
        assert_eq!(
            client
                .get(format!("{tts_base}{tts_path}"))
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
    }

    // 1b. Demo mode (?demo=degraded) rejects ALL effect/vars mutations with 409, while catalog stays read-only
    let demo_cat: Value = client
        .get(format!("{admin_base}/api/station/led/catalog?demo=degraded"))
        .bearer_auth("led-secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(demo_cat["ok"], true);
    assert_eq!(demo_cat["engine_available"], false);
    assert_eq!(demo_cat["effects"].as_array().unwrap().len(), 0);

    assert_eq!(
        client
            .put(format!("{admin_base}/api/station/led/effects/my_fx?demo=degraded"))
            .bearer_auth("led-secret")
            .json(&json!({ "source": "({render(){}})" }))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        client
            .delete(format!("{admin_base}/api/station/led/effects/my_fx?demo=degraded"))
            .bearer_auth("led-secret")
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        client
            .put(format!("{admin_base}/api/station/led/effects/Matrix/vars?demo=degraded"))
            .bearer_auth("led-secret")
            .json(&json!({ "color": "#112233" }))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        client
            .delete(format!("{admin_base}/api/station/led/effects/Matrix/vars?demo=degraded"))
            .bearer_auth("led-secret")
            .send()
            .await
            .unwrap()
            .status(),
        409
    );

    // 2. GET /api/station/led/catalog (full and include_source=false)
    let cat: Value = client
        .get(format!("{admin_base}/api/station/led/catalog"))
        .bearer_auth("led-secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cat["ok"], true);
    assert_eq!(cat["engine_available"], true);
    assert_eq!(cat["effects"].as_array().unwrap().len(), 2);
    assert!(cat["effects"][1]["source"].as_str().is_some());

    let cat_lean: Value = client
        .get(format!(
            "{admin_base}/api/station/led/catalog?include_source=false"
        ))
        .bearer_auth("led-secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(cat_lean["effects"][1].get("source").is_none());

    // /api/status must stay lean (no JS source payloads)
    let status_text = client
        .get(format!("{admin_base}/api/status"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!status_text.contains("render()"));

    // 3. Strict ID validation rejects traversal/bad chars with 400
    let bad_id = client
        .put(format!("{admin_base}/api/station/led/effects/bad.id!"))
        .bearer_auth("led-secret")
        .json(&json!({ "source": "({render(){}})" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_id.status(), 400);

    // 4. Built-in overwrite -> 409, JS dry-run error -> 400
    assert_eq!(
        client
            .put(format!("{admin_base}/api/station/led/effects/Matrix"))
            .bearer_auth("led-secret")
            .json(&json!({ "source": "({render(){}})" }))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        client
            .put(format!("{admin_base}/api/station/led/effects/my_fx"))
            .bearer_auth("led-secret")
            .json(&json!({ "source": "SYNTAX_ERROR" }))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    // >32 KiB script rejected with 400; >64 KiB body rejected directly with 413; upstream 413 forwarded
    let oversized = "a".repeat(32 * 1024 + 1);
    assert_eq!(
        client
            .put(format!("{admin_base}/api/station/led/effects/my_fx"))
            .bearer_auth("led-secret")
            .json(&json!({ "source": oversized }))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    let over_body_limit = "a".repeat(70 * 1024);
    assert_eq!(
        client
            .put(format!("{admin_base}/api/station/led/effects/my_fx"))
            .bearer_auth("led-secret")
            .json(&json!({ "source": over_body_limit }))
            .send()
            .await
            .unwrap()
            .status(),
        413
    );
    assert_eq!(
        client
            .put(format!("{admin_base}/api/station/led/effects/my_fx"))
            .bearer_auth("led-secret")
            .json(&json!({ "source": "UPSTREAM_413" }))
            .send()
            .await
            .unwrap()
            .status(),
        413
    );

    // 5. Create custom effect -> refreshes available_effects so POST /api/station/led accepts it + vars
    let put_ok: Value = client
        .put(format!("{admin_base}/api/station/led/effects/my_fx"))
        .bearer_auth("led-secret")
        .json(&json!({ "source": "({render(){}})" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(put_ok["ok"], true);
    assert_eq!(put_ok["effect"]["id"], "my_fx");
    assert!(put_ok["led_panel"]["available_effects"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "my_fx"));

    let post_custom = client
        .post(format!("{admin_base}/api/station/led"))
        .bearer_auth("led-secret")
        .json(&json!({ "effect": "my_fx", "vars": { "color": "#0088ff" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(post_custom.status(), 200);
    assert_eq!(patches.lock().await.len(), 1);
    assert_eq!(
        patches.lock().await[0].vars.as_ref().unwrap()["color"],
        "#0088ff"
    );

    // 6. PUT / DELETE vars override
    let put_vars: Value = client
        .put(format!("{admin_base}/api/station/led/effects/Matrix/vars"))
        .bearer_auth("led-secret")
        .json(&json!({ "color": "#112233" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(put_vars["ok"], true);
    assert_eq!(put_vars["has_override"], true);
    assert_eq!(put_vars["vars"]["color"], "#112233");

    let del_vars: Value = client
        .delete(format!("{admin_base}/api/station/led/effects/Matrix/vars"))
        .bearer_auth("led-secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(del_vars["ok"], true);
    assert_eq!(del_vars["has_override"], false);
    assert_eq!(del_vars["vars"]["color"], "#00ff44");

    // 7. DELETE active custom effect switches led_panel.effect to "None" and removes from available_effects
    *cal.runtime_effect.lock().await = "my_fx".to_string();
    let del_ok: Value = client
        .delete(format!("{admin_base}/api/station/led/effects/my_fx"))
        .bearer_auth("led-secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(del_ok["ok"], true);
    assert_eq!(del_ok["deleted"], "my_fx");
    assert_eq!(del_ok["runtime"]["effect"], "None");
    assert_eq!(del_ok["led_panel"]["effect"], "None");
    assert!(!del_ok["led_panel"]["available_effects"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "my_fx"));
    assert_eq!(deleted_effects.lock().await.as_slice(), &["my_fx"]);

    server.stop().await;
    cal_task.abort();
}

#[test]
fn test_styles_css_curly_brace_balance() {
    let css_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../web/src/index.css");
    let css = std::fs::read_to_string(&css_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", css_path.display()));

    let bytes = css.as_bytes();
    let mut i = 0;
    let mut line: usize = 1;
    let mut depth: isize = 0;
    let mut in_comment = false;
    let mut string_quote: Option<u8> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
        }

        if in_comment {
            if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                in_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }

        if let Some(q) = string_quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                string_quote = None;
            }
            i += 1;
            continue;
        }

        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            in_comment = true;
            i += 2;
            continue;
        }

        match b {
            b'\'' | b'"' => string_quote = Some(b),
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                assert!(
                    depth >= 0,
                    "unexpected closing '}}' at {}:{} (brace depth became {depth})",
                    css_path.display(),
                    line
                );
            }
            _ => {}
        }
        i += 1;
    }

    assert!(!in_comment, "unclosed CSS comment in {}", css_path.display());
    assert!(
        string_quote.is_none(),
        "unclosed CSS string literal in {}",
        css_path.display()
    );
    assert_eq!(
        depth,
        0,
        "unbalanced '{{'/'}}' in {} (final brace depth = {depth})",
        css_path.display()
    );
}
