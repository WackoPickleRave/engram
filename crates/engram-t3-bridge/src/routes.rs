use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use subtle::ConstantTimeEq;

use crate::t3_cli::{T3ErrorKind, T3ExecError, T3Runner};

#[derive(Clone)]
pub struct AppState {
    pub runner: Arc<dyn T3Runner>,
    pub token: String,
    pub default_project: Option<String>,
}

impl AppState {
    pub fn new(runner: Arc<dyn T3Runner>, token: String, default_project: Option<String>) -> Self {
        Self {
            runner,
            token,
            default_project,
        }
    }
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/api/t3/status", get(t3_status))
        .route("/api/t3/threads", get(list_threads))
        .route("/api/t3/threads/start", post(start_thread))
        .route("/api/t3/threads/{id}", get(show_thread))
        .route("/api/t3/threads/{id}/send", post(send_thread))
        .route("/api/t3/workflows", get(list_workflows))
        .route("/api/t3/workflows/questions", get(list_workflow_questions))
        .route("/api/t3/workflows/{id}", get(show_workflow))
        .route("/api/t3/workflows/{id}/cancel", post(cancel_workflow))
        .with_state(state)
}

fn check_auth(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    if state.token.is_empty() {
        return Ok(());
    }
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some(provided) = auth.strip_prefix("Bearer ").map(str::trim) else {
        return Err(err_resp(
            StatusCode::UNAUTHORIZED,
            "auth_failed",
            "missing or invalid Authorization header",
        ));
    };
    let ok = provided.as_bytes().len() == state.token.as_bytes().len()
        && bool::from(provided.as_bytes().ct_eq(state.token.as_bytes()));
    if !ok {
        return Err(err_resp(
            StatusCode::UNAUTHORIZED,
            "auth_failed",
            "invalid bearer token",
        ));
    }
    Ok(())
}

fn err_resp(status: StatusCode, reason: &str, message: &str) -> Response {
    (
        status,
        Json(json!({
            "ok": false,
            "reason": reason,
            "error": message,
        })),
    )
        .into_response()
}

fn map_exec_err(err: T3ExecError) -> Response {
    match err.kind {
        T3ErrorKind::NotRunning => err_resp(
            StatusCode::SERVICE_UNAVAILABLE,
            "t3_not_running",
            &err.message,
        ),
        T3ErrorKind::Timeout => err_resp(StatusCode::GATEWAY_TIMEOUT, "timeout", &err.message),
        T3ErrorKind::CommandFailed => {
            err_resp(StatusCode::BAD_GATEWAY, "command_failed", &err.message)
        }
        T3ErrorKind::InvalidOutput => {
            err_resp(StatusCode::BAD_GATEWAY, "invalid_output", &err.message)
        }
    }
}

fn ok_resp(data: Value) -> Response {
    (StatusCode::OK, Json(json!({ "ok": true, "data": data }))).into_response()
}

fn clean_arg(value: &str) -> Result<String, Response> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(err_resp(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "argument must not be empty",
        ));
    }
    if trimmed.contains('\0') {
        return Err(err_resp(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "argument contains NUL byte",
        ));
    }
    Ok(trimmed.to_string())
}

async fn health() -> impl IntoResponse {
    Json(json!({ "ok": true, "service": "engram-t3-bridge" }))
}

async fn t3_status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&state, &headers) {
        return r;
    }
    let args = vec!["status".to_string(), "--json".to_string()];
    match state.runner.run_json(&args, None).await {
        Ok(data) => ok_resp(data),
        Err(err) => map_exec_err(err),
    }
}

#[derive(Deserialize)]
struct ListThreadsQuery {
    project: Option<String>,
}

async fn list_threads(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ListThreadsQuery>,
) -> Response {
    if let Err(r) = check_auth(&state, &headers) {
        return r;
    }
    let mut args = vec!["thread".to_string(), "list".to_string()];
    let project = q
        .project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| state.default_project.clone());
    if let Some(proj) = project {
        let proj = match clean_arg(&proj) {
            Ok(v) => v,
            Err(r) => return r,
        };
        args.push("--project".to_string());
        args.push(proj);
    }
    args.push("--json".to_string());
    match state.runner.run_json(&args, None).await {
        Ok(data) => ok_resp(data),
        Err(err) => map_exec_err(err),
    }
}

#[derive(Deserialize)]
struct ShowThreadQuery {
    messages: Option<u32>,
}

async fn show_thread(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<ShowThreadQuery>,
) -> Response {
    if let Err(r) = check_auth(&state, &headers) {
        return r;
    }
    let id = match clean_arg(&id) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut args = vec!["thread".to_string(), "show".to_string()];
    if let Some(n) = q.messages {
        args.push("--messages".to_string());
        args.push(n.clamp(1, 200).to_string());
    }
    args.push("--json".to_string());
    args.push(id);
    match state.runner.run_json(&args, None).await {
        Ok(data) => ok_resp(data),
        Err(err) => map_exec_err(err),
    }
}

#[derive(Deserialize)]
struct StartThreadBody {
    project: Option<String>,
    message: String,
    title: Option<String>,
    #[serde(default)]
    generate_title: bool,
    provider: Option<String>,
    model: Option<String>,
    worktree: Option<String>,
    branch: Option<String>,
    #[serde(default)]
    wait: bool,
}

async fn start_thread(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<StartThreadBody>,
) -> Response {
    if let Err(r) = check_auth(&state, &headers) {
        return r;
    }
    let project = body
        .project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| state.default_project.clone());
    let Some(project) = project else {
        return err_resp(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "project is required (or set T3_DEFAULT_PROJECT)",
        );
    };
    let project = match clean_arg(&project) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let message = match clean_arg(&body.message) {
        Ok(v) => v,
        Err(r) => return r,
    };

    let mut args = vec!["thread".to_string(), "start".to_string()];
    if let Some(title) = body.title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--title".to_string());
        args.push(title.to_string());
    }
    if body.generate_title {
        args.push("--generate-title".to_string());
    }
    if let Some(provider) = body
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        args.push("--provider".to_string());
        args.push(provider.to_string());
    }
    if let Some(model) = body.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--model".to_string());
        args.push(model.to_string());
    }
    if let Some(wt) = body
        .worktree
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        args.push("--worktree".to_string());
        args.push(wt.to_string());
    }
    if let Some(br) = body
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        args.push("--branch".to_string());
        args.push(br.to_string());
    }
    if body.wait {
        args.push("--wait".to_string());
    }
    args.push("--json".to_string());
    args.push(project);
    args.push("-".to_string());

    match state.runner.run_json(&args, Some(&message)).await {
        Ok(data) => ok_resp(data),
        Err(err) => map_exec_err(err),
    }
}

#[derive(Deserialize)]
struct SendThreadBody {
    message: String,
    #[serde(default)]
    wait: bool,
}

async fn send_thread(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<SendThreadBody>,
) -> Response {
    if let Err(r) = check_auth(&state, &headers) {
        return r;
    }
    let id = match clean_arg(&id) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let message = match clean_arg(&body.message) {
        Ok(v) => v,
        Err(r) => return r,
    };

    let mut args = vec!["thread".to_string(), "send".to_string()];
    if body.wait {
        args.push("--wait".to_string());
    }
    args.push("--json".to_string());
    args.push(id);
    args.push("-".to_string());

    match state.runner.run_json(&args, Some(&message)).await {
        Ok(data) => ok_resp(data),
        Err(err) => map_exec_err(err),
    }
}

async fn list_workflows(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&state, &headers) {
        return r;
    }
    let args = vec!["workflow".to_string(), "list".to_string(), "--json".to_string()];
    match state.runner.run_json(&args, None).await {
        Ok(data) => ok_resp(data),
        Err(err) => map_exec_err(err),
    }
}

async fn list_workflow_questions(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&state, &headers) {
        return r;
    }
    let args = vec![
        "workflow".to_string(),
        "questions".to_string(),
        "--json".to_string(),
    ];
    match state.runner.run_json(&args, None).await {
        Ok(data) => ok_resp(data),
        Err(err) => map_exec_err(err),
    }
}

async fn show_workflow(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = check_auth(&state, &headers) {
        return r;
    }
    let id = match clean_arg(&id) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let args = vec![
        "workflow".to_string(),
        "show".to_string(),
        "--json".to_string(),
        id,
    ];
    match state.runner.run_json(&args, None).await {
        Ok(data) => ok_resp(data),
        Err(err) => map_exec_err(err),
    }
}

async fn cancel_workflow(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = check_auth(&state, &headers) {
        return r;
    }
    let id = match clean_arg(&id) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let args = vec![
        "workflow".to_string(),
        "cancel".to_string(),
        "--json".to_string(),
        id,
    ];
    match state.runner.run_json(&args, None).await {
        Ok(data) => ok_resp(data),
        Err(err) => map_exec_err(err),
    }
}
