use std::sync::Arc;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use engram_media_mcp::ma_client::{validate_media_url, MediaServiceClient};
use engram_media_mcp::MediaMcpServer;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

#[tokio::test]
async fn test_media_mcp_initialize_list_and_tools_call() {
    let player_state = Arc::new(Mutex::new(json!({
        "player_id": "sendspin-station2",
        "display_name": "Яндекс Станция 2",
        "available": true,
        "state": "playing",
        "provider": "sendspin",
        "volume_level": 60,
        "elapsed_time": 12.5,
        "current_media": { "title": "So What", "artist": "Miles Davis", "duration": 540 }
    })));

    // Mock Music Assistant API
    let ma_router = Router::new()
        .route(
            "/api",
            post(|State(st): State<Arc<Mutex<Value>>>, Json(body): Json<Value>| async move {
                let cmd = body["command"].as_str().unwrap_or("");
                let args = body.get("args").cloned().unwrap_or_else(|| json!({}));
                let mut ps = st.lock().await;
                match cmd {
                    "players/all" => Json(json!({ "result": [ps.clone()] })),
                    "music/search" => Json(json!({
                        "result": {
                            "tracks": [{ "uri": "library://track/42", "name": "So What" }]
                        }
                    })),
                    "players/cmd/volume_set" => {
                        ps["volume_level"] = args["volume_level"].clone();
                        Json(json!({ "result": { "ok": true } }))
                    }
                    _ => Json(json!({ "result": { "ok": true } })),
                }
            }),
        )
        .with_state(Arc::clone(&player_state));

    let ma_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ma_port = ma_listener.local_addr().unwrap().port();
    let ma_task = tokio::spawn(async move {
        let _ = axum::serve(ma_listener, ma_router).await;
    });

    // Mock Browser Audio Bridge
    let br_router = Router::new()
        .route(
            "/session/open",
            post(|Json(body): Json<Value>| async move {
                Json(json!({ "ok": true, "browser_open": true, "active_url": body["url"] }))
            }),
        )
        .route(
            "/session/stop",
            post(|| async { Json(json!({ "ok": true, "browser_open": false })) }),
        )
        .route(
            "/status",
            get(|| async { Json(json!({ "status": "ok", "browser_open": true })) }),
        );
    let br_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let br_port = br_listener.local_addr().unwrap().port();
    let br_task = tokio::spawn(async move {
        let _ = axum::serve(br_listener, br_router).await;
    });

    let client = Arc::new(
        MediaServiceClient::new(
            format!("http://127.0.0.1:{ma_port}"),
            "ma-tok".into(),
            "Яндекс Станция 2".into(),
            format!("http://127.0.0.1:{br_port}"),
            "http://127.0.0.1:18098/stream.mp3".into(),
        )
        .unwrap(),
    );
    let srv = MediaMcpServer::new(client);

    // 1. initialize & tools/list
    let init = srv
        .handle_rpc(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }))
        .await
        .unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(init["result"]["serverInfo"]["name"], "engram-media-mcp");

    let list = srv
        .handle_rpc(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
        .await
        .unwrap();
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![
            "media_search_and_play",
            "media_play_url",
            "media_play_browser_audio",
            "browser_credentials_find",
            "browser_credentials_fill",
            "messengers_list",
            "media_control",
            "media_now_playing",
            "music_artist_profile",
            "music_find_similar",
            "music_explore_style",
            "cast_discover_devices",
            "cast_list_devices",
            "cast_bind_device",
            "cast_unbind_device",
            "cast_browser_start",
            "cast_browser_stop",
            "cast_update_stream_settings",
            "station_led_get",
            "station_led_set",
            "station_led_effect",
        ]
    );

    // 2. HTTP /healthz & /mcp (including 204 for notifications)
    let mcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mcp_port = mcp_listener.local_addr().unwrap().port();
    let mcp_router = srv.build_http_router();
    let mcp_task = tokio::spawn(async move {
        let _ = axum::serve(mcp_listener, mcp_router).await;
    });

    let http = reqwest::Client::new();
    let h = http
        .get(format!("http://127.0.0.1:{mcp_port}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(h.status(), 200);

    let notif = http
        .post(format!("http://127.0.0.1:{mcp_port}/mcp"))
        .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .send()
        .await
        .unwrap();
    assert_eq!(notif.status(), 204);

    // 3. Call all 5 tools
    for (id, name, args) in [
        (10, "media_search_and_play", json!({ "query": "So What", "media_type": "track" })),
        (11, "media_play_url", json!({ "url": "https://cdn.example.com/stream.mp3" })),
        (12, "media_play_browser_audio", json!({ "action": "start", "url": "https://example.org/radio" })),
        (13, "media_control", json!({ "action": "volume", "value": "-10" })),
        (14, "media_now_playing", json!({})),
    ] {
        let resp: Value = http
            .post(format!("http://127.0.0.1:{mcp_port}/mcp"))
            .json(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": name, "arguments": args }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], false, "tool {name} failed: {resp}");
        let inner: Value =
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["ok"], true);
    }
    assert_eq!(player_state.lock().await["volume_level"], 50);

    mcp_task.abort();
    ma_task.abort();
    br_task.abort();
}

#[tokio::test]
async fn test_media_play_url_rejects_flag_injection_and_non_http_schemes() {
    for bad in [
        "--exec=touch /tmp/pwn",
        " --exec=id",
        "-f best",
        "file:///etc/passwd",
        "ftp://example.com/audio.mp3",
        "javascript:alert(1)",
        "ytsearch:something",
        "",
    ] {
        assert!(
            validate_media_url(bad).is_err(),
            "expected invalid URL to be rejected: {bad:?}"
        );
    }
    assert!(validate_media_url("http://127.0.0.1:18098/stream.flac").is_ok());
    assert!(validate_media_url("http://127.0.0.1:18098/stream.mp3").is_ok());
    assert!(validate_media_url("https://example.com/watch?v=123").is_ok());

    let client = Arc::new(
        MediaServiceClient::new(
            "http://127.0.0.1:9".into(),
            String::new(),
            "Station".into(),
            "http://127.0.0.1:9".into(),
            "http://127.0.0.1:18098/stream.mp3".into(),
        )
        .unwrap(),
    );
    let srv = MediaMcpServer::new(Arc::clone(&client));

    for bad in ["--exec=touch /tmp/pwn", "file:///etc/passwd", "ftp://host/a.mp3"] {
        let direct = client.play_url(bad, None).await.unwrap();
        assert_eq!(direct["ok"], false, "play_url must reject {bad}");

        let rpc = srv
            .handle_rpc(json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "tools/call",
                "params": {
                    "name": "media_play_url",
                    "arguments": { "url": bad }
                }
            }))
            .await
            .unwrap();
        let inner: Value =
            serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["ok"], false, "MCP media_play_url must reject {bad}");
    }
}

#[tokio::test]
async fn media_mcp_fetches_token_and_retries_on_401() {
    use axum::extract::State as AxumState;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use axum::Router;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[derive(Clone)]
    struct MockState {
        refresh_count: Arc<AtomicUsize>,
    }

    let st = MockState {
        refresh_count: Arc::new(AtomicUsize::new(0)),
    };

    let core_app = Router::new()
        .route(
            "/api/media/music-assistant/refresh",
            post(|AxumState(s): AxumState<MockState>, headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(
                    headers.get("authorization").and_then(|v| v.to_str().ok()),
                    Some("Bearer core-admin-tok")
                );
                let n = s.refresh_count.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    assert_eq!(body["force"], false);
                    (StatusCode::OK, Json(json!({ "ok": true, "token": "ma-tok-1" })))
                } else {
                    assert_eq!(body["force"], true);
                    (StatusCode::OK, Json(json!({ "ok": true, "token": "ma-tok-2" })))
                }
            }),
        )
        .with_state(st.clone());

    let core_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let core_addr = core_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(core_listener, core_app).await;
    });

    let ma_app = Router::new().route(
        "/api",
        post(|headers: HeaderMap| async move {
            let auth = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if auth == "Bearer ma-tok-2" {
                (
                    StatusCode::OK,
                    Json(json!({
                        "result": [{
                            "player_id": "station_1",
                            "display_name": "Station",
                            "available": true,
                            "state": "playing",
                            "provider": "sendspin",
                            "volume_level": 42,
                            "current_media": { "title": "Song", "artist": "Band" }
                        }]
                    })),
                )
            } else {
                (StatusCode::UNAUTHORIZED, Json(json!({ "error": "expired" })))
            }
        }),
    );

    let ma_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ma_addr = ma_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(ma_listener, ma_app).await;
    });

    let client = MediaServiceClient::new(
        format!("http://{ma_addr}"),
        String::new(),
        "Station".into(),
        "http://127.0.0.1:9".into(),
        String::new(),
    )
    .unwrap()
    .with_core_auth(format!("http://{core_addr}"), "core-admin-tok".into());

    let now = client.now_playing().await;
    assert!(now.connected);
    assert_eq!(now.title, "Song");
    assert_eq!(st.refresh_count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn test_cast_mcp_tools_routing() {
    use axum::http::HeaderMap;
    use axum::routing::delete;

    let core_app = Router::new()
        .route(
            "/api/cast/state",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                assert_eq!(auth, "Bearer mcp-tok");
                Json(json!({ "ok": true, "devices": [], "session": { "active": false } }))
            }),
        )
        .route(
            "/api/cast/discover",
            post(|| async { Json(json!({ "ok": true, "devices": [{ "host": "192.168.1.50", "name": "TV" }] })) }),
        )
        .route(
            "/api/cast/devices",
            post(|Json(body): Json<Value>| async move {
                Json(json!({ "ok": true, "device": body }))
            }),
        )
        .route(
            "/api/cast/devices/{id}",
            delete(|| async { Json(json!({ "ok": true })) }),
        )
        .route(
            "/api/cast/start",
            post(|Json(body): Json<Value>| async move {
                Json(json!({ "ok": true, "started": body }))
            }),
        )
        .route(
            "/api/cast/stop",
            post(|| async { Json(json!({ "ok": true, "active": false })) }),
        )
        .route(
            "/api/cast/settings",
            post(|Json(body): Json<Value>| async move {
                Json(json!({ "ok": true, "stream_settings": body }))
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, core_app).await;
    });

    let client = Arc::new(
        MediaServiceClient::new(
            "http://127.0.0.1:9".into(),
            String::new(),
            "Station".into(),
            "http://127.0.0.1:9".into(),
            String::new(),
        )
        .unwrap()
        .with_core_auth(format!("http://{addr}"), "mcp-tok".into()),
    );
    let srv = MediaMcpServer::new(client);

    let list_resp = srv
        .handle_rpc(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .await
        .unwrap();
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    for expected in [
        "cast_discover_devices",
        "cast_list_devices",
        "cast_bind_device",
        "cast_unbind_device",
        "cast_browser_start",
        "cast_browser_stop",
        "cast_update_stream_settings",
    ] {
        assert!(
            tools.iter().any(|t| t["name"] == expected),
            "missing MCP tool {expected}"
        );
    }

    for tool_name in ["cast_browser_start", "cast_update_stream_settings"] {
        let tool = tools.iter().find(|t| t["name"] == tool_name).unwrap();
        let audio_enum = tool["inputSchema"]["properties"]["audio_output"]["enum"]
            .as_array()
            .expect("audio_output enum missing");
        assert_eq!(audio_enum, &[json!("station"), json!("cast")]);
    }

    for (id, name, args) in [
        (2, "cast_list_devices", json!({})),
        (3, "cast_discover_devices", json!({ "subnet_cidr": "192.168.1.0/24" })),
        (4, "cast_bind_device", json!({ "host": "192.168.1.50", "name": "TV", "is_default": true })),
        (5, "cast_browser_start", json!({ "device": "TV", "resolution": "1080p", "fps": 30, "audio_output": "cast" })),
        (6, "cast_update_stream_settings", json!({ "latency_preset": "ultra_low", "audio_output": "station" })),
        (7, "cast_browser_stop", json!({})),
        (8, "cast_unbind_device", json!({ "device": "TV" })),
    ] {
        let resp = srv
            .handle_rpc(json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": name, "arguments": args }
            }))
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], false, "tool {name} failed: {resp}");
    }
}

#[tokio::test]
async fn test_music_knowledge_tools_fusion_cache_and_queue_mode() {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::extract::Query;
    use engram_media_mcp::music_knowledge::{
        normalize_style_request, MusicKnowledgeConfig, MusicKnowledgeService,
    };

    // 1. Bilingual style normalization checks
    let ru_pp = normalize_style_request("пост-панк", None, None);
    assert_eq!(ru_pp.canonical_tags, vec!["post-punk"]);
    assert!(ru_pp.is_broad_style);
    assert!(ru_pp.region_label.is_none());

    let ru_dark_pp = normalize_style_request("русский пост-панк", Some("мрачный"), None);
    assert!(ru_dark_pp.canonical_tags.contains(&"post-punk".to_string()));
    assert!(ru_dark_pp.canonical_tags.contains(&"dark".to_string()));
    assert!(!ru_dark_pp.is_broad_style);
    assert_eq!(ru_dark_pp.region_label.as_deref(), Some("RU"));

    // 2. Mock MusicBrainz + ListenBrainz Labs/Core + Last.fm + Music Assistant
    let mb_hits = Arc::new(AtomicUsize::new(0));
    let mb_hits_clone = Arc::clone(&mb_hits);

    let mb_router = Router::new()
        .route(
            "/ws/2/artist/",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let counter = Arc::clone(&mb_hits_clone);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let q = params.get("query").cloned().unwrap_or_default();
                    if q.contains("post-punk") {
                        Json(json!({
                            "artists": [
                                {
                                    "id": "064db6e8-fdfb-4acb-a327-fc2de75b37de",
                                    "name": "Кино",
                                    "type": "Group",
                                    "country": "RU",
                                    "score": 100,
                                    "disambiguation": "Soviet rock band",
                                    "life-span": { "begin": "1981", "end": "1990", "ended": true },
                                    "tags": [{ "count": 9, "name": "russian rock" }, { "count": 7, "name": "post-punk" }]
                                },
                                {
                                    "id": "10035361-1091-4926-9951-a9c89f55a7c0",
                                    "name": "Молчат Дома",
                                    "type": "Group",
                                    "country": "BY",
                                    "score": 95,
                                    "life-span": { "begin": "2017", "ended": false },
                                    "tags": [{ "count": 12, "name": "post-punk" }, { "count": 8, "name": "darkwave" }]
                                }
                            ]
                        }))
                    } else {
                        Json(json!({
                            "artists": [
                                {
                                    "id": "8f6bd1e4-fbe1-4f50-aa9b-94c450ec0f11",
                                    "name": "Portishead",
                                    "type": "Group",
                                    "country": "GB",
                                    "score": 100,
                                    "tags": [{ "count": 20, "name": "trip hop" }]
                                }
                            ]
                        }))
                    }
                }
            }),
        )
        .route(
            "/ws/2/artist/{mbid}",
            get(|| async {
                Json(json!({
                    "id": "8f6bd1e4-fbe1-4f50-aa9b-94c450ec0f11",
                    "name": "Portishead",
                    "type": "Group",
                    "country": "GB",
                    "area": { "name": "United Kingdom" },
                    "life-span": { "begin": "1991", "ended": false },
                    "tags": [{ "count": 20, "name": "trip hop" }, { "count": 10, "name": "downtempo" }],
                    "relations": [
                        { "type": "member of band", "direction": "backward", "artist": { "name": "Beth Gibbons" } },
                        { "type": "member of band", "direction": "backward", "artist": { "name": "Geoff Barrow" } }
                    ],
                    "release-groups": [
                        { "title": "Dummy", "primary-type": "Album", "secondary-types": [], "first-release-date": "1994-08-22" },
                        { "title": "Live Roseland", "primary-type": "Album", "secondary-types": ["Live"], "first-release-date": "1998-11-02" }
                    ]
                }))
            }),
        );

    let lb_router = Router::new()
        .route(
            "/similar-artists/json",
            get(|| async {
                Json(json!([
                    { "artist_mbid": "10adbe5e-a2c0-4bf3-8249-2b4cbf6e6ca8", "name": "Massive Attack", "score": 8000 },
                    { "artist_mbid": "a74b1b7f-71a5-4011-9441-d0b5e4122711", "name": "Radiohead", "score": 6000 },
                    { "artist_mbid": "cb67438a-7f50-4f2b-a6f1-2bb2729fd538", "name": "Air", "score": 4500 }
                ]))
            }),
        )
        .route(
            "/similar-recordings/json",
            get(|| async {
                Json(json!([
                    { "recording_mbid": "rec-1", "recording_name": "Teardrop", "artist_credit_name": "Massive Attack", "release_name": "Mezzanine", "score": 1200 },
                    { "recording_mbid": "rec-2", "recording_name": "Angel", "artist_credit_name": "Massive Attack", "release_name": "Mezzanine", "score": 900 },
                    { "recording_mbid": "rec-3", "recording_name": "Unfinished Sympathy", "artist_credit_name": "Massive Attack", "release_name": "Blue Lines", "score": 850 },
                    { "recording_mbid": "rec-4", "recording_name": "La Femme d'Argent", "artist_credit_name": "Air", "release_name": "Moon Safari", "score": 700 }
                ]))
            }),
        )
        .route(
            "/mlhd-similar-recordings/json",
            get(|| async { Json(json!([])) }),
        )
        .route(
            "/recording-search/json",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                let q = params.get("query").cloned().unwrap_or_default().to_lowercase();
                if q.contains("кино") {
                    Json(json!([
                        { "recording_mbid": "rec-kino-1", "recording_name": "Группа крови", "artist_credit_name": "Кино", "release_name": "Группа крови" }
                    ]))
                } else if q.contains("молчат") {
                    Json(json!([
                        { "recording_mbid": "rec-md-1", "recording_name": "Судно", "artist_credit_name": "Молчат Дома", "release_name": "Этажи" }
                    ]))
                } else {
                    Json(json!([
                        { "recording_mbid": "145f5c43-0ac2-4886-8b09-63d0e92ded5d", "recording_name": "Glory Box", "artist_credit_name": "Portishead", "release_name": "Dummy" }
                    ]))
                }
            }),
        )
        .route(
            "/tag-similarity/json",
            get(|| async {
                Json(json!([
                    { "similar_tag": "darkwave", "count": 210 },
                    { "similar_tag": "coldwave", "count": 140 },
                    { "similar_tag": "00s", "count": 90 }
                ]))
            }),
        )
        .route(
            "/1/metadata/recording/",
            get(|| async {
                Json(json!({
                    "145f5c43-0ac2-4886-8b09-63d0e92ded5d": {
                        "tag": { "artist": [{ "tag": "trip hop" }] }
                    }
                }))
            }),
        );

    let lfm_router = Router::new().route(
        "/2.0/",
        get(|Query(params): Query<HashMap<String, String>>| async move {
            let method = params.get("method").map(String::as_str).unwrap_or("");
            match method {
                "artist.getSimilar" => Json(json!({
                    "similarartists": {
                        "artist": [
                            { "name": "Massive Attack", "match": "0.95" },
                            { "name": "Tricky", "match": "0.88" }
                        ]
                    }
                })),
                "artist.getTopTracks" => Json(json!({
                    "toptracks": {
                        "track": [{ "name": "Glory Box", "artist": { "name": "Portishead" } }]
                    }
                })),
                _ => Json(json!({})),
            }
        }),
    );

    let last_queue_option = Arc::new(Mutex::new(String::new()));
    let last_queue_opt_clone = Arc::clone(&last_queue_option);
    let ma_router = Router::new().route(
        "/api",
        post(move |Json(body): Json<Value>| {
            let q_opt = Arc::clone(&last_queue_opt_clone);
            async move {
                let cmd = body["command"].as_str().unwrap_or("");
                match cmd {
                    "players/all" => Json(json!({
                        "result": [{
                            "player_id": "station2",
                            "display_name": "Яндекс Станция 2",
                            "available": true,
                            "state": "playing",
                            "current_media": { "title": "Glory Box", "artist": "Portishead" }
                        }]
                    })),
                    "music/search" => Json(json!({
                        "result": { "tracks": [{ "uri": "library://track/77", "name": "Teardrop" }] }
                    })),
                    "player_queues/play_media" => {
                        *q_opt.lock().await = body["args"]["option"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        Json(json!({ "result": { "ok": true } }))
                    }
                    _ => Json(json!({ "result": { "ok": true } })),
                }
            }
        }),
    );

    let (mb_listener, lb_listener, lfm_listener, ma_listener) = tokio::join!(
        TcpListener::bind("127.0.0.1:0"),
        TcpListener::bind("127.0.0.1:0"),
        TcpListener::bind("127.0.0.1:0"),
        TcpListener::bind("127.0.0.1:0"),
    );
    let (mb_addr, lb_addr, lfm_addr, ma_addr) = (
        mb_listener.as_ref().unwrap().local_addr().unwrap(),
        lb_listener.as_ref().unwrap().local_addr().unwrap(),
        lfm_listener.as_ref().unwrap().local_addr().unwrap(),
        ma_listener.as_ref().unwrap().local_addr().unwrap(),
    );
    tokio::spawn(async move { let _ = axum::serve(mb_listener.unwrap(), mb_router).await; });
    tokio::spawn(async move { let _ = axum::serve(lb_listener.unwrap(), lb_router).await; });
    tokio::spawn(async move { let _ = axum::serve(lfm_listener.unwrap(), lfm_router).await; });
    tokio::spawn(async move { let _ = axum::serve(ma_listener.unwrap(), ma_router).await; });

    let tmp_cache = tempfile::tempdir().unwrap();
    let knowledge = Arc::new(
        MusicKnowledgeService::new(MusicKnowledgeConfig {
            musicbrainz_url: format!("http://{mb_addr}/ws/2"),
            listenbrainz_api_url: format!("http://{lb_addr}/1"),
            listenbrainz_labs_url: format!("http://{lb_addr}"),
            listenbrainz_token: None,
            lastfm_api_url: format!("http://{lfm_addr}/2.0/"),
            lastfm_api_key: Some("test-lfm-key".to_string()),
            cache_dir: Some(tmp_cache.path().to_path_buf()),
            user_agent: "ENGRAM-Test/0.1".to_string(),
        })
        .unwrap(),
    );
    let client = Arc::new(
        MediaServiceClient::new(
            format!("http://{ma_addr}"),
            "ma-tok".into(),
            "Яндекс Станция 2".into(),
            "http://127.0.0.1:9".into(),
            String::new(),
        )
        .unwrap(),
    );
    let srv = MediaMcpServer::with_knowledge(client, knowledge);

    // A. music_artist_profile: checks MusicBrainz metadata + relations + studio-only discography + ListenBrainz/Last.fm fusion
    let profile_rpc = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0",
            "id": 100,
            "method": "tools/call",
            "params": { "name": "music_artist_profile", "arguments": { "artist": "Portishead" } }
        }))
        .await
        .unwrap();
    assert_eq!(profile_rpc["result"]["isError"], false);
    let profile: Value = serde_json::from_str(
        profile_rpc["result"]["content"][0]["text"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(profile["artist"]["name"], "Portishead");
    assert_eq!(profile["key_releases"].as_array().unwrap().len(), 1); // Live release filtered out
    assert!(profile["relations"]["members"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m == "Beth Gibbons"));
    // Massive Attack appears in both ListenBrainz and Last.fm -> top consensus score
    assert_eq!(profile["similar_artists"][0]["name"], "Massive Attack");
    assert_eq!(
        profile["similar_artists"][0]["sources"].as_array().unwrap().len(),
        2
    );

    // Repeat call should hit cache without incrementing MusicBrainz search count
    let hits_before = mb_hits.load(Ordering::SeqCst);
    let _ = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0",
            "id": 101,
            "method": "tools/call",
            "params": { "name": "music_artist_profile", "arguments": { "artist": "Portishead" } }
        }))
        .await
        .unwrap();
    assert_eq!(mb_hits.load(Ordering::SeqCst), hits_before);

    // B. music_find_similar with use_now_playing=true + exclude_artists + per-artist diversity cap
    let sim_rpc = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0",
            "id": 102,
            "method": "tools/call",
            "params": {
                "name": "music_find_similar",
                "arguments": {
                    "use_now_playing": true,
                    "exclude_artists": ["Radiohead"],
                    "limit": 4
                }
            }
        }))
        .await
        .unwrap();
    assert_eq!(sim_rpc["result"]["isError"], false);
    let sim: Value =
        serde_json::from_str(sim_rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(sim["seed"]["from_now_playing"], true);
    assert_eq!(sim["seed"]["artist"], "Portishead");
    assert_eq!(sim["seed"]["track"], "Glory Box");
    assert!(!sim["similar_artists"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["name"] == "Radiohead"));
    // Max 2 tracks per artist prioritized before 3rd Massive Attack track -> Air appears in top 3
    let tracks = sim["similar_tracks"].as_array().unwrap();
    assert!(tracks.iter().take(3).any(|t| t["artist"] == "Air"));

    // C. music_explore_style with Russian style query
    let style_rpc = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0",
            "id": 103,
            "method": "tools/call",
            "params": {
                "name": "music_explore_style",
                "arguments": { "style": "пост-панк", "language_or_region": "ru" }
            }
        }))
        .await
        .unwrap();
    assert_eq!(style_rpc["result"]["isError"], false);
    let style: Value =
        serde_json::from_str(style_rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(style["canonical_tags"], json!(["post-punk"]));
    assert_eq!(style["is_broad_style"], true);
    assert_eq!(style["region"], "RU");
    // Noisy decade tag "00s" filtered out; clean substyles preserved
    assert!(style["related_substyles"]
        .as_array()
        .unwrap()
        .contains(&json!("darkwave")));
    assert!(!style["related_substyles"]
        .as_array()
        .unwrap()
        .contains(&json!("00s")));
    assert_eq!(style["archetype_examples"].as_array().unwrap().len(), 2);
    assert!(!style["recommended_tracks"].as_array().unwrap().is_empty());

    // D. media_search_and_play with queue_mode="add"
    let q_rpc = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0",
            "id": 104,
            "method": "tools/call",
            "params": {
                "name": "media_search_and_play",
                "arguments": { "query": "Massive Attack - Teardrop", "queue_mode": "add" }
            }
        }))
        .await
        .unwrap();
    assert_eq!(q_rpc["result"]["isError"], false);
    assert_eq!(*last_queue_option.lock().await, "add");
}

#[tokio::test]
async fn test_browser_audio_start_variants_and_ma_error_code_3_diagnostics() {
    use axum::http::StatusCode;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct MockState {
        played_media: Mutex<Vec<String>>,
        opened_urls: Mutex<Vec<String>>,
        stops: AtomicUsize,
    }

    let state = Arc::new(MockState::default());

    // Mock Music Assistant API (Linux network_mode: host): rejects unreachable stream URLs
    // with HTTP 400 error_code=3 and accepts the host loopback browser stream URL.
    let ma_router = Router::new()
        .route(
            "/api",
            post(|State(st): State<Arc<MockState>>, Json(body): Json<Value>| async move {
                let cmd = body["command"].as_str().unwrap_or("");
                let msg_id = body["message_id"].as_str().unwrap_or("f614c78e4f");
                let args = body.get("args").cloned().unwrap_or_else(|| json!({}));
                match cmd {
                    "players/all" => (
                        StatusCode::OK,
                        Json(json!({
                            "result": [{
                                "player_id": "plb6d9af2d8228",
                                "display_name": "Яндекс Станция 2",
                                "available": true,
                                "state": "idle",
                                "provider": "sendspin",
                                "volume_level": 50
                            }]
                        })),
                    ),
                    "player_queues/play_media" => {
                        let media = args["media"].as_str().unwrap_or("").to_string();
                        st.played_media.lock().await.push(media.clone());
                        if media != "http://127.0.0.1:18098/stream.mp3" {
                            return (
                                StatusCode::BAD_REQUEST,
                                Json(json!({
                                    "message_id": msg_id,
                                    "error_code": 3,
                                    "details": "The data provided is invalid or could not be processed.",
                                    "data": null
                                })),
                            );
                        }
                        (StatusCode::OK, Json(json!({ "result": { "ok": true } })))
                    }
                    "players/cmd/stop" => {
                        st.stops.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, Json(json!({ "result": { "ok": true } })))
                    }
                    _ => (StatusCode::OK, Json(json!({ "result": { "ok": true } }))),
                }
            }),
        )
        .with_state(Arc::clone(&state));

    let ma_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ma_port = ma_listener.local_addr().unwrap().port();
    let ma_task = tokio::spawn(async move {
        let _ = axum::serve(ma_listener, ma_router).await;
    });

    // Mock Browser Audio Bridge on host loopback
    let br_router = Router::new()
        .route(
            "/status",
            get(|| async {
                Json(json!({
                    "status": "ok",
                    "ffmpeg_available": true,
                    "sink": "engram_browser",
                    "active_streams": 0,
                    "browser_open": true
                }))
            }),
        )
        .route(
            "/session/open",
            post(|State(st): State<Arc<MockState>>, Json(body): Json<Value>| async move {
                st.opened_urls
                    .lock()
                    .await
                    .push(body["url"].as_str().unwrap_or("").to_string());
                Json(json!({
                    "ok": true,
                    "browser_open": true,
                    "active_url": body["url"]
                }))
            }),
        )
        .route(
            "/session/stop",
            post(|| async {
                Json(json!({
                    "ok": true,
                    "ffmpeg_available": true,
                    "sink": "engram_browser",
                    "active_streams": 0,
                    "browser_open": false
                }))
            }),
        )
        .with_state(Arc::clone(&state));

    let br_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let br_port = br_listener.local_addr().unwrap().port();
    let br_task = tokio::spawn(async move {
        let _ = axum::serve(br_listener, br_router).await;
    });

    // Mock engram-core keeping playback mode = "browser"
    let core_router = Router::new().route(
        "/internal/media/playback-mode",
        get(|| async {
            Json(json!({
                "mode": "browser",
                "browser_music_service": "youtube_music",
                "service_url": "https://music.youtube.com"
            }))
        }),
    );
    let core_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let core_port = core_listener.local_addr().unwrap().port();
    let core_task = tokio::spawn(async move {
        let _ = axum::serve(core_listener, core_router).await;
    });

    let yt_url = "https://music.youtube.com/watch?v=m_ZeOmmE_ec&list=OLAK5uy_klOpTGZnBGXOWZgl35GGjxv9IFgQOhSpI";
    let unreachable_stream_url = "http://127.0.0.1:19999/unreachable.mp3";
    let stream_url = "http://127.0.0.1:18098/stream.mp3";

    // A. Unreachable stream_url reproduces HTTP 400 error_code=3 across all start variants,
    // while stop succeeds, and the error surfaces the failing stream_url for diagnosis.
    let failing_client = Arc::new(
        MediaServiceClient::new(
            format!("http://127.0.0.1:{ma_port}"),
            "ma-tok".into(),
            "Яндекс Станция 2".into(),
            format!("http://127.0.0.1:{br_port}"),
            unreachable_stream_url.into(),
        )
        .unwrap()
        .with_core_auth(format!("http://127.0.0.1:{core_port}"), String::new()),
    );
    let failing_srv = MediaMcpServer::new(Arc::clone(&failing_client));

    let stop_rpc = failing_srv
        .handle_rpc(json!({
            "jsonrpc": "2.0",
            "id": 200,
            "method": "tools/call",
            "params": { "name": "media_play_browser_audio", "arguments": { "action": "stop" } }
        }))
        .await
        .unwrap();
    assert_eq!(stop_rpc["result"]["isError"], false);

    for (id, args) in [
        (201, json!({ "action": "start", "label": "Crystal Castles" })),
        (202, json!({ "action": "start" })),
        (203, json!({ "action": "start", "url": yt_url })),
    ] {
        let rpc = failing_srv
            .handle_rpc(json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": "media_play_browser_audio", "arguments": args }
            }))
            .await
            .unwrap();
        assert_eq!(rpc["result"]["isError"], true);
        let raw_text = rpc["result"]["content"][0]["text"].as_str().unwrap_or("");
        let inner: Value = serde_json::from_str(raw_text).unwrap();
        let err_msg = inner["error"].as_str().unwrap_or("");
        assert!(
            err_msg.contains("\"error_code\":3"),
            "expected MA error_code 3, got: {err_msg}"
        );
        assert!(
            err_msg.contains(unreachable_stream_url),
            "error should include failing stream_url for diagnosis, got: {err_msg}"
        );
    }

    // B. Production loopback stream_url succeeds across all start/stop variants while mode stays browser.
    state.played_media.lock().await.clear();
    let working_client = Arc::new(
        MediaServiceClient::new(
            format!("http://127.0.0.1:{ma_port}"),
            "ma-tok".into(),
            "Яндекс Станция 2".into(),
            format!("http://127.0.0.1:{br_port}"),
            stream_url.into(),
        )
        .unwrap()
        .with_core_auth(format!("http://127.0.0.1:{core_port}"), String::new()),
    );
    let working_srv = MediaMcpServer::new(Arc::clone(&working_client));
    assert_eq!(working_client.fetch_playback_settings().await.mode, "browser");

    for (id, args) in [
        (210, json!({ "action": "start", "label": "Crystal Castles" })),
        (211, json!({ "action": "start" })),
        (212, json!({ "action": "stop" })),
        (213, json!({ "action": "start" })),
        (214, json!({ "action": "start", "url": yt_url })),
    ] {
        let rpc = working_srv
            .handle_rpc(json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": "media_play_browser_audio", "arguments": args }
            }))
            .await
            .unwrap();
        assert_eq!(rpc["result"]["isError"], false, "call {id} failed: {rpc}");
        let inner: Value =
            serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["ok"], true);
    }

    let played = state.played_media.lock().await.clone();
    assert_eq!(
        played,
        vec![stream_url, stream_url, stream_url, stream_url]
    );

    ma_task.abort();
    br_task.abort();
    core_task.abort();
}

#[tokio::test]
async fn test_messengers_list_tool_routing() {
    use axum::http::HeaderMap;

    let core_app = Router::new().route(
        "/api/messengers",
        get(|headers: HeaderMap| async move {
            let auth = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert_eq!(auth, "Bearer msg-tok");
            Json(json!({
                "ok": true,
                "entries": [
                    {
                        "id": "abc123",
                        "name": "Telegram",
                        "url": "https://web.telegram.org",
                        "note": "personal",
                        "updated_at": "2026-01-01T00:00:00Z"
                    }
                ]
            }))
        }),
    );
    let core_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let core_addr = core_listener.local_addr().unwrap();
    let core_task = tokio::spawn(async move {
        let _ = axum::serve(core_listener, core_app).await;
    });

    let client = Arc::new(
        MediaServiceClient::new(
            "http://127.0.0.1:1".into(),
            String::new(),
            "Station 2".into(),
            "http://127.0.0.1:1".into(),
            "http://127.0.0.1:1/stream.wav".into(),
        )
        .unwrap()
        .with_core_auth(format!("http://{core_addr}"), "msg-tok".into()),
    );

    let srv = MediaMcpServer::new(client);
    let rpc = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "messengers_list", "arguments": {} }
        }))
        .await
        .unwrap();
    assert_eq!(rpc["result"]["isError"], false, "rpc failed: {rpc}");
    let inner: Value =
        serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(inner["ok"], true);
    assert_eq!(inner["entries"][0]["name"], "Telegram");
    assert_eq!(inner["entries"][0]["url"], "https://web.telegram.org");

    core_task.abort();
}

#[tokio::test]
async fn test_station_led_tools_schema_and_routing() {
    use axum::{
        extract::{Path as AxumPath, Query, State as AxumState},
        http::{HeaderMap, StatusCode},
        routing::put,
    };
    use std::collections::HashMap;

    type RecordedCalls = Arc<tokio::sync::Mutex<Vec<(String, Value)>>>;

    let recorded: RecordedCalls = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let core_app = Router::new()
        .route(
            "/api/station/led/catalog",
            get(
                |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert_eq!(auth, "Bearer led-tok");
                    let inc = q.get("include_source").map(String::as_str) != Some("false");
                    let mut fx = json!({
                        "id": "Matrix",
                        "builtin": true,
                        "meta": { "name": "Matrix", "description": "" },
                        "schema": { "color": { "type": "color", "default": "#00ff44" } },
                        "vars": { "color": "#00ff44" },
                        "has_override": false
                    });
                    if inc {
                        fx["source"] = json!("({render(){}})");
                    }
                    Json(json!({
                        "ok": true,
                        "engine_available": true,
                        "effects": [fx],
                        "led_panel": { "effect": "Matrix" }
                    }))
                },
            ),
        )
        .route(
            "/api/station/led",
            post(
                |AxumState(rec): AxumState<RecordedCalls>, Json(body): Json<Value>| async move {
                    rec.lock().await.push(("POST /api/station/led".into(), body.clone()));
                    Json(json!({ "ok": true, "led_panel": { "effect": body["effect"] } }))
                },
            ),
        )
        .route(
            "/api/station/led/effects/{id}",
            put(
                |AxumState(rec): AxumState<RecordedCalls>,
                 AxumPath(id): AxumPath<String>,
                 Json(body): Json<Value>| async move {
                    rec.lock()
                        .await
                        .push((format!("PUT /effects/{id}"), body));
                    (StatusCode::OK, Json(json!({ "ok": true, "effect": { "id": id } })))
                },
            )
            .delete(
                |AxumState(rec): AxumState<RecordedCalls>, AxumPath(id): AxumPath<String>| async move {
                    rec.lock()
                        .await
                        .push((format!("DELETE /effects/{id}"), json!({})));
                    (StatusCode::OK, Json(json!({ "ok": true, "deleted": id })))
                },
            ),
        )
        .route(
            "/api/station/led/effects/{id}/vars",
            axum::routing::delete(
                |AxumState(rec): AxumState<RecordedCalls>, AxumPath(id): AxumPath<String>| async move {
                    rec.lock()
                        .await
                        .push((format!("DELETE /effects/{id}/vars"), json!({})));
                    (
                        StatusCode::OK,
                        Json(json!({ "ok": true, "id": id, "vars": {}, "has_override": false })),
                    )
                },
            ),
        )
        .with_state(Arc::clone(&recorded));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let core_task = tokio::spawn(async move {
        let _ = axum::serve(listener, core_app).await;
    });

    let client = Arc::new(
        MediaServiceClient::new(
            "http://127.0.0.1:1".into(),
            String::new(),
            "Station 2".into(),
            "http://127.0.0.1:1".into(),
            "http://127.0.0.1:1/stream.wav".into(),
        )
        .unwrap()
        .with_core_auth(format!("http://{addr}"), "led-tok".into()),
    );
    let srv = MediaMcpServer::new(client);

    // 1. tools/list exposes all 3 station_led_* tools
    let list_rpc = srv
        .handle_rpc(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .await
        .unwrap();
    let tool_names: Vec<&str> = list_rpc["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(tool_names.contains(&"station_led_get"));
    assert!(tool_names.contains(&"station_led_set"));
    assert!(tool_names.contains(&"station_led_effect"));

    // 2. station_led_get omits source by default and includes when include_source=true
    let get_lean = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "station_led_get", "arguments": {} }
        }))
        .await
        .unwrap();
    assert_eq!(get_lean["result"]["isError"], false);
    let lean_val: Value =
        serde_json::from_str(get_lean["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(lean_val["effects"][0].get("source").is_none());

    let get_full = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "station_led_get", "arguments": { "include_source": true } }
        }))
        .await
        .unwrap();
    let full_val: Value =
        serde_json::from_str(get_full["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(full_val["effects"][0]["source"], "({render(){}})");

    // 3. station_led_set converts #RRGGBB to [r,g,b] floats and forwards vars
    let set_rpc = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {
                "name": "station_led_set",
                "arguments": {
                    "on": true,
                    "rgb": "#ff0080",
                    "effect": "Matrix",
                    "vars": { "color": "#0088ff" }
                }
            }
        }))
        .await
        .unwrap();
    assert_eq!(set_rpc["result"]["isError"], false);
    {
        let rec = recorded.lock().await;
        assert_eq!(rec[0].0, "POST /api/station/led");
        let rgb = rec[0].1["rgb"].as_array().unwrap();
        assert!((rgb[0].as_f64().unwrap() - 1.0).abs() < 1e-4);
        assert!(rgb[1].as_f64().unwrap().abs() < 1e-4);
        assert!((rgb[2].as_f64().unwrap() - 128.0 / 255.0).abs() < 1e-3);
        assert_eq!(rec[0].1["vars"]["color"], "#0088ff");
    }

    // 4. station_led_effect routes upsert, delete, reset_vars, and rejects invalid id
    for (id_req, args, expected_op) in [
        (
            5,
            json!({ "action": "upsert", "id": "my_fx", "source": "({render(){}})" }),
            "PUT /effects/my_fx",
        ),
        (
            6,
            json!({ "action": "reset_vars", "id": "Matrix" }),
            "DELETE /effects/Matrix/vars",
        ),
        (
            7,
            json!({ "action": "delete", "id": "my_fx" }),
            "DELETE /effects/my_fx",
        ),
    ] {
        let rpc = srv
            .handle_rpc(json!({
                "jsonrpc": "2.0", "id": id_req, "method": "tools/call",
                "params": { "name": "station_led_effect", "arguments": args }
            }))
            .await
            .unwrap();
        assert_eq!(rpc["result"]["isError"], false, "call {id_req} failed: {rpc}");
        assert_eq!(recorded.lock().await.last().unwrap().0, expected_op);
    }

    let bad_id = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0", "id": 8, "method": "tools/call",
            "params": { "name": "station_led_effect", "arguments": { "action": "delete", "id": "../bad" } }
        }))
        .await
        .unwrap();
    assert_eq!(bad_id["result"]["isError"], true);

    core_task.abort();
}

#[tokio::test]
async fn test_play_browser_audio_idempotency_and_audio_warning() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockState {
        status_payload: Mutex<Value>,
        post_start_status: Mutex<Option<Value>>,
        player_payload: Mutex<Value>,
        session_open_calls: AtomicUsize,
        play_media_calls: AtomicUsize,
    }

    let stream_url = "http://127.0.0.1:18098/stream.mp3";
    let state = Arc::new(MockState {
        status_payload: Mutex::new(json!({
            "status": "ok",
            "streaming": false,
            "active_streams": 0,
            "audio_active": true,
            "active_url": "https://soundcloud.com/other/track"
        })),
        post_start_status: Mutex::new(None),
        player_payload: Mutex::new(json!({
            "player_id": "sendspin-station2",
            "display_name": "Яндекс Станция 2",
            "available": true,
            "state": "idle",
            "current_media": null
        })),
        session_open_calls: AtomicUsize::new(0),
        play_media_calls: AtomicUsize::new(0),
    });

    let ma_router = Router::new()
        .route(
            "/api",
            post(|State(st): State<Arc<MockState>>, Json(body): Json<Value>| async move {
                match body["command"].as_str().unwrap_or("") {
                    "players/all" => {
                        let p = st.player_payload.lock().await.clone();
                        Json(json!({ "result": [p] }))
                    }
                    "player_queues/play_media" => {
                        st.play_media_calls.fetch_add(1, Ordering::SeqCst);
                        if let Some(next) = st.post_start_status.lock().await.take() {
                            *st.status_payload.lock().await = next;
                        }
                        Json(json!({ "result": { "ok": true } }))
                    }
                    _ => Json(json!({ "result": { "ok": true } })),
                }
            }),
        )
        .with_state(Arc::clone(&state));

    let br_router = Router::new()
        .route(
            "/status",
            get(|State(st): State<Arc<MockState>>| async move {
                Json(st.status_payload.lock().await.clone())
            }),
        )
        .route(
            "/session/open",
            post(|State(st): State<Arc<MockState>>, Json(body): Json<Value>| async move {
                st.session_open_calls.fetch_add(1, Ordering::SeqCst);
                Json(json!({ "ok": true, "active_url": body["url"] }))
            }),
        )
        .with_state(Arc::clone(&state));

    let ma_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ma_port = ma_listener.local_addr().unwrap().port();
    let ma_task = tokio::spawn(async move {
        let _ = axum::serve(ma_listener, ma_router).await;
    });

    let br_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let br_port = br_listener.local_addr().unwrap().port();
    let br_task = tokio::spawn(async move {
        let _ = axum::serve(br_listener, br_router).await;
    });

    let client = MediaServiceClient::new(
        format!("http://127.0.0.1:{ma_port}"),
        "ma-tok".into(),
        "Яндекс Станция 2".into(),
        format!("http://127.0.0.1:{br_port}"),
        stream_url.into(),
    )
    .unwrap();

    // (a1) audio_active == true -> skips POST /session/open even when url differs
    let res_active = client
        .play_browser_audio("start", Some("https://soundcloud.com/artist/song"), None)
        .await
        .unwrap();
    assert_eq!(res_active["ok"], true);
    assert_eq!(state.session_open_calls.load(Ordering::SeqCst), 0);
    assert_eq!(state.play_media_calls.load(Ordering::SeqCst), 1);
    assert!(res_active.get("warning").is_none());

    // (a2) active_url matches requested url (modulo trailing slash) -> skips POST /session/open
    // (c) post-start re-probe returns live bridge status with audio_active == false -> warning included
    *state.status_payload.lock().await = json!({
        "status": "ok",
        "streaming": false,
        "active_streams": 0,
        "audio_active": false,
        "active_url": "https://soundcloud.com/artist/song"
    });
    *state.post_start_status.lock().await = Some(json!({
        "status": "ok",
        "streaming": true,
        "active_streams": 1,
        "pulse_active_sink_inputs": 0,
        "audio_active": false,
        "active_url": "https://soundcloud.com/artist/song"
    }));
    let res_warn = client
        .play_browser_audio("start", Some("https://soundcloud.com/artist/song/"), None)
        .await
        .unwrap();
    assert_eq!(res_warn["ok"], true);
    assert_eq!(state.session_open_calls.load(Ordering::SeqCst), 0);
    assert_eq!(state.play_media_calls.load(Ordering::SeqCst), 2);
    assert_eq!(res_warn["bridge"]["active_streams"], 1);
    assert_eq!(res_warn["warning"], "no_browser_audio_detected");

    // (b) streaming == true and MA already playing bridge_stream_url -> skips play_media
    *state.status_payload.lock().await = json!({
        "status": "ok",
        "streaming": true,
        "active_streams": 1,
        "audio_active": true,
        "active_url": "https://soundcloud.com/artist/song"
    });
    *state.player_payload.lock().await = json!({
        "player_id": "sendspin-station2",
        "display_name": "Яндекс Станция 2",
        "available": true,
        "state": "playing",
        "current_media": { "uri": stream_url }
    });
    let res_idem = client
        .play_browser_audio("start", None, Some("SoundCloud"))
        .await
        .unwrap();
    assert_eq!(res_idem["ok"], true);
    assert_eq!(res_idem["player"]["already_playing"], true);
    assert_eq!(state.play_media_calls.load(Ordering::SeqCst), 2);
    assert!(res_idem.get("warning").is_none());

    ma_task.abort();
    br_task.abort();
}
