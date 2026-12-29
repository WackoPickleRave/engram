use std::sync::Arc;

use axum::extract::Path;
use axum::http::HeaderMap;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use engram_tasks_mcp::{CoreTasksHttpClient, TasksMcpServer};
use serde_json::{json, Value};
use tokio::net::TcpListener;

#[tokio::test]
async fn test_tasks_mcp_initialize_list_and_proxy_calls_with_bearer() {
    let check_auth = |headers: &HeaderMap| -> bool {
        headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            == Some("Bearer tasks-secret")
    };

    let core_router = Router::new()
        .route(
            "/api/tasks/spawn",
            post(move |headers: HeaderMap, Json(body): Json<Value>| async move {
                if !check_auth(&headers) {
                    return Json(json!({ "ok": false, "error": "unauthorized" }));
                }
                Json(json!({
                    "ok": true,
                    "task_id": "worker_abcd1234",
                    "title": body["title"],
                    "status": "running"
                }))
            }),
        )
        .route(
            "/api/tasks",
            get(move |headers: HeaderMap| async move {
                if !check_auth(&headers) {
                    return Json(json!({ "ok": false, "error": "unauthorized" }));
                }
                Json(json!({
                    "ok": true,
                    "tasks": [{ "task_id": "worker_abcd1234", "status": "running" }]
                }))
            }),
        )
        .route(
            "/api/tasks/{task_id}",
            get(move |headers: HeaderMap, Path(tid): Path<String>| async move {
                if !check_auth(&headers) {
                    return Json(json!({ "ok": false, "error": "unauthorized" }));
                }
                if tid == "worker_abcd1234" {
                    Json(json!({ "ok": true, "task_id": tid, "status": "running" }))
                } else {
                    Json(json!({ "ok": false, "error": "task_not_found" }))
                }
            }),
        )
        .route(
            "/api/tasks/{task_id}/steer",
            post(move |headers: HeaderMap, Path(tid): Path<String>, Json(_b): Json<Value>| async move {
                if !check_auth(&headers) {
                    return Json(json!({ "ok": false, "error": "unauthorized" }));
                }
                Json(json!({ "ok": true, "task_id": tid, "status": "running" }))
            }),
        )
        .route(
            "/api/tasks/{task_id}/cancel",
            post(move |headers: HeaderMap, Path(tid): Path<String>| async move {
                if !check_auth(&headers) {
                    return Json(json!({ "ok": false, "error": "unauthorized" }));
                }
                Json(json!({ "ok": true, "task_id": tid, "status": "cancelled" }))
            }),
        )
        .route(
            "/api/notify/send",
            post(move |headers: HeaderMap, Json(body): Json<Value>| async move {
                if !check_auth(&headers) {
                    return Json(json!({ "ok": false, "error": "unauthorized" }));
                }
                if body["body"].as_str().unwrap_or("").trim().is_empty() {
                    return Json(json!({ "ok": false, "error": "body_required" }));
                }
                Json(json!({ "ok": true, "provider": "bark" }))
            }),
        )
        .route(
            "/api/calendar/events",
            get(move |headers: HeaderMap| async move {
                if !check_auth(&headers) {
                    return Json(json!({ "ok": false, "error": "unauthorized" }));
                }
                Json(json!({
                    "ok": true,
                    "events": [{ "id": "ev-1", "title": "Встреча" }]
                }))
            })
            .post(move |headers: HeaderMap, Json(body): Json<Value>| async move {
                if !check_auth(&headers) {
                    return Json(json!({ "ok": false, "error": "unauthorized" }));
                }
                if body["title"].as_str().unwrap_or("").trim().is_empty() {
                    return Json(json!({ "ok": false, "error": "title_required" }));
                }
                Json(json!({
                    "ok": true,
                    "event": {
                        "id": "ev-1",
                        "title": body["title"],
                        "created_by": body["created_by"]
                    }
                }))
            }),
        )
        .route(
            "/api/calendar/events/{id}",
            patch(move |headers: HeaderMap, Path(id): Path<String>, Json(body): Json<Value>| async move {
                if !check_auth(&headers) {
                    return Json(json!({ "ok": false, "error": "unauthorized" }));
                }
                if id != "ev-1" {
                    return Json(json!({ "ok": false, "error": "calendar_event_not_found" }));
                }
                Json(json!({ "ok": true, "event": { "id": id, "title": body["title"] } }))
            })
            .delete(move |headers: HeaderMap, Path(id): Path<String>| async move {
                if !check_auth(&headers) {
                    return Json(json!({ "ok": false, "error": "unauthorized" }));
                }
                if id != "ev-1" {
                    return Json(json!({ "ok": false, "error": "calendar_event_not_found" }));
                }
                Json(json!({ "ok": true, "deleted": true, "id": id }))
            }),
        );

    let core_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let core_port = core_listener.local_addr().unwrap().port();
    let core_task = tokio::spawn(async move {
        let _ = axum::serve(core_listener, core_router).await;
    });

    let backend = Arc::new(
        CoreTasksHttpClient::new(
            format!("http://127.0.0.1:{core_port}"),
            "tasks-secret".into(),
        )
        .unwrap(),
    );
    let srv = TasksMcpServer::new(backend);

    // 1. initialize & tools/list
    let init = srv
        .handle_rpc(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }))
        .await
        .unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(init["result"]["serverInfo"]["name"], "engram-tasks-mcp");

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
            "task_spawn",
            "task_list",
            "task_status",
            "task_steer",
            "task_cancel",
            "phone_notify",
            "calendar_list",
            "calendar_create",
            "calendar_update",
            "calendar_delete"
        ]
    );

    // 2. HTTP /healthz + /mcp calls
    let mcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mcp_port = mcp_listener.local_addr().unwrap().port();
    let router = srv.build_http_router();
    let mcp_task = tokio::spawn(async move {
        let _ = axum::serve(mcp_listener, router).await;
    });

    let http = reqwest::Client::new();
    assert_eq!(
        http.get(format!("http://127.0.0.1:{mcp_port}/healthz"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    for (id, name, args, expect_err) in [
        (3, "task_spawn", json!({ "title": "Аудит", "prompt": "Проверь" }), false),
        (4, "task_list", json!({ "include_completed": true }), false),
        (5, "task_status", json!({ "task_id": "worker_abcd1234" }), false),
        (6, "task_steer", json!({ "task_id": "worker_abcd1234", "instruction": "Быстрее" }), false),
        (7, "task_cancel", json!({ "task_id": "worker_abcd1234" }), false),
        (8, "task_status", json!({ "task_id": "missing" }), true),
        (9, "phone_notify", json!({ "title": "Список", "body": "Молоко, хлеб", "level": "active" }), false),
        (10, "phone_notify", json!({ "body": "" }), true),
        (11, "calendar_list", json!({ "from": "2026-05-01", "to": "2026-05-31" }), false),
        (12, "calendar_create", json!({ "title": "Созвон", "start_at": "2026-05-10T10:00:00Z", "description": "Обсудить план" }), false),
        (13, "calendar_update", json!({ "id": "ev-1", "title": "Созвон v2", "location": null }), false),
        (14, "calendar_delete", json!({ "id": "ev-1" }), false),
        (15, "calendar_delete", json!({ "id": "missing" }), true),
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
        assert_eq!(resp["result"]["isError"], expect_err, "tool {name}: {resp}");
    }

    mcp_task.abort();
    core_task.abort();
}

#[tokio::test]
async fn test_tasks_mcp_calendar_non_2xx_errors_path_validation_and_patch_semantics() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    let hit_count = Arc::new(AtomicUsize::new(0));
    let last_patch_body = Arc::new(tokio::sync::Mutex::new(Value::Null));

    let hc_patch = Arc::clone(&hit_count);
    let lp_patch = Arc::clone(&last_patch_body);
    let hc_del = Arc::clone(&hit_count);

    let core_router = Router::new()
        .route(
            "/api/calendar/events",
            get(|| async {
                (StatusCode::INTERNAL_SERVER_ERROR, "upstream database locked").into_response()
            })
            .post(|Json(body): Json<Value>| async move {
                if body.get("title").and_then(|v| v.as_str()) == Some("bad-json-no-ok") {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "message": "validation failed" })),
                    )
                        .into_response();
                }
                (
                    StatusCode::CREATED,
                    Json(json!({
                        "ok": true,
                        "event": {
                            "id": "ev-2",
                            "title": body["title"],
                            "created_by": body["created_by"],
                            "kind": body["kind"],
                            "task_prompt": body["task_prompt"],
                            "enabled": body["enabled"],
                            "has_description_key": body.get("description").is_some(),
                        }
                    })),
                )
                    .into_response()
            }),
        )
        .route(
            "/api/calendar/events/{id}",
            patch(move |Path(id): Path<String>, Json(body): Json<Value>| {
                let hc = Arc::clone(&hc_patch);
                let lp = Arc::clone(&lp_patch);
                async move {
                    hc.fetch_add(1, Ordering::SeqCst);
                    *lp.lock().await = body.clone();
                    if id == "missing" {
                        return (
                            StatusCode::NOT_FOUND,
                            Json(json!({ "ok": false, "error": "calendar_event_not_found" })),
                        )
                            .into_response();
                    }
                    (StatusCode::OK, Json(json!({ "ok": true, "event": { "id": id } })))
                        .into_response()
                }
            })
            .delete(move |Path(id): Path<String>| {
                let hc = Arc::clone(&hc_del);
                async move {
                    hc.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::NOT_FOUND,
                        Json(json!({ "ok": false, "error": format!("not_found:{id}") })),
                    )
                        .into_response()
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let core_task = tokio::spawn(async move {
        let _ = axum::serve(listener, core_router).await;
    });

    let backend = Arc::new(
        CoreTasksHttpClient::new(format!("http://127.0.0.1:{port}"), String::new()).unwrap(),
    );
    let srv = TasksMcpServer::new(backend);

    // 1. Plain-text HTTP 500 propagates as isError: true
    let list_err = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "calendar_list", "arguments": {} }
        }))
        .await
        .unwrap();
    assert_eq!(list_err["result"]["isError"], true);
    let list_text = list_err["result"]["content"][0]["text"].as_str().unwrap();
    assert!(list_text.contains("HTTP 500"), "unexpected error payload: {list_text}");

    // 2. Non-2xx JSON without `ok` field is wrapped with ok=false -> isError: true
    let create_err = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "calendar_create",
                "arguments": { "title": "bad-json-no-ok", "start_at": "2026-05-10T10:00:00Z" }
            }
        }))
        .await
        .unwrap();
    assert_eq!(create_err["result"]["isError"], true);

    // 3. calendar_create omits null description and forces created_by="ai"
    let create_ok = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "calendar_create",
                "arguments": {
                    "title": "Обед",
                    "start_at": "2026-05-10T13:00:00Z",
                    "description": null
                }
            }
        }))
        .await
        .unwrap();
    assert_eq!(create_ok["result"]["isError"], false);
    let created_payload: Value =
        serde_json::from_str(create_ok["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(created_payload["event"]["created_by"], "ai");
    assert_eq!(created_payload["event"]["has_description_key"], false);

    // 4. Path-traversal, percent-encoded, whitespace, & non-allowlist IDs are rejected locally without hitting core
    for bad_id in [
        "",
        "   ",
        ".",
        "..",
        "../subscription",
        "%2e%2e%2fsubscription",
        "a/b",
        "a\\b",
        "ev-1?x=1",
        "ev-1#frag",
        "ev 1",
        "ev\n1",
    ] {
        for tool in ["calendar_update", "calendar_delete"] {
            let resp = srv
                .handle_rpc(json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": { "id": bad_id } }
                }))
                .await
                .unwrap();
            assert_eq!(resp["result"]["isError"], true, "{tool} must reject id={bad_id:?}");
        }
    }
    assert_eq!(
        hit_count.load(Ordering::SeqCst),
        0,
        "invalid IDs must never reach core HTTP endpoints"
    );

    // 5. calendar_update forwards only provided keys + explicit nulls (never wipes omitted fields)
    let patch_ok = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "calendar_update",
                "arguments": {
                    "id": "ev-2",
                    "title": "Обновлённый обед",
                    "rrule": null
                }
            }
        }))
        .await
        .unwrap();
    assert_eq!(patch_ok["result"]["isError"], false);
    let forwarded = last_patch_body.lock().await.clone();
    assert_eq!(forwarded["title"], "Обновлённый обед");
    assert!(forwarded.get("rrule").is_some() && forwarded["rrule"].is_null());
    assert!(forwarded.get("description").is_none());
    assert!(forwarded.get("location").is_none());
    assert!(forwarded.get("start_at").is_none());

    // 6. HTTP 404 JSON error propagates isError: true
    let patch_404 = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "calendar_update",
                "arguments": { "id": "missing", "title": "X" }
            }
        }))
        .await
        .unwrap();
    assert_eq!(patch_404["result"]["isError"], true);

    // 7. calendar_create & calendar_update forward kind, task_prompt, and enabled
    let create_ai = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "calendar_create",
                "arguments": {
                    "title": "Утренняя сводка",
                    "start_at": "2026-05-10T09:00:00+03:00",
                    "rrule": "FREQ=DAILY",
                    "kind": "ai_task",
                    "task_prompt": "Собери новости за ночь",
                    "enabled": true
                }
            }
        }))
        .await
        .unwrap();
    assert_eq!(create_ai["result"]["isError"], false);
    let created_ai: Value =
        serde_json::from_str(create_ai["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(created_ai["event"]["kind"], "ai_task");
    assert_eq!(created_ai["event"]["task_prompt"], "Собери новости за ночь");
    assert_eq!(created_ai["event"]["enabled"], true);

    let patch_ai = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "calendar_update",
                "arguments": {
                    "id": "ev-2",
                    "kind": "ai_task",
                    "task_prompt": "Обновлённый промпт",
                    "enabled": false
                }
            }
        }))
        .await
        .unwrap();
    assert_eq!(patch_ai["result"]["isError"], false);
    let forwarded_ai = last_patch_body.lock().await.clone();
    assert_eq!(forwarded_ai["kind"], "ai_task");
    assert_eq!(forwarded_ai["task_prompt"], "Обновлённый промпт");
    assert_eq!(forwarded_ai["enabled"], false);
    assert!(forwarded_ai.get("title").is_none());

    // 8. calendar_update distinguishes explicit task_prompt=null (clears) vs omitted task_prompt (preserves)
    let clear_prompt = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "calendar_update",
                "arguments": {
                    "id": "ev-2",
                    "kind": "event",
                    "task_prompt": null
                }
            }
        }))
        .await
        .unwrap();
    assert_eq!(clear_prompt["result"]["isError"], false);
    let forwarded_clear = last_patch_body.lock().await.clone();
    assert_eq!(forwarded_clear["kind"], "event");
    assert!(
        forwarded_clear.get("task_prompt").is_some() && forwarded_clear["task_prompt"].is_null(),
        "explicit null task_prompt must be forwarded to clear it"
    );

    let preserve_prompt = srv
        .handle_rpc(json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "calendar_update",
                "arguments": {
                    "id": "ev-2",
                    "enabled": true
                }
            }
        }))
        .await
        .unwrap();
    assert_eq!(preserve_prompt["result"]["isError"], false);
    let forwarded_preserve = last_patch_body.lock().await.clone();
    assert_eq!(forwarded_preserve["enabled"], true);
    assert!(
        forwarded_preserve.get("task_prompt").is_none(),
        "omitted task_prompt must not be included in PATCH payload"
    );

    core_task.abort();
}
