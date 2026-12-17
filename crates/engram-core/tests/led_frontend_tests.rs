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
    let offline_ctrl = Arc::new(StubLedController {
        state_store: store.clone(),
        offline: true,
        patches: Arc::clone(&patches),
    });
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
    let live_ctrl = Arc::new(StubLedController {
        state_store: store.clone(),
        offline: false,
        patches: Arc::clone(&patches),
    });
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

    server.stop().await;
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
