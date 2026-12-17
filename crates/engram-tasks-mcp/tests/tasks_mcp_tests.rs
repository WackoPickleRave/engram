use std::sync::Arc;

use axum::extract::Path;
use axum::http::HeaderMap;
use axum::routing::{get, post};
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
            "phone_notify"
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
