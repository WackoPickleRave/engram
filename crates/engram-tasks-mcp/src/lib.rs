use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use reqwest::Client;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub const SERVER_NAME: &str = "engram-tasks-mcp";
pub const SERVER_VERSION: &str = "0.1.0";
pub const PROTOCOL_VERSION: &str = "2024-11-05";

pub fn tools_spec() -> Value {
    json!([
        {
            "name": "task_spawn",
            "description": "Spawn an independent background OpenCode worker session and immediately return task_id without blocking voice dialogue.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "Short Russian title for dashboard & voice updates" },
                    "prompt": { "type": "string", "description": "Detailed task instruction for the background worker" },
                    "cwd": { "type": ["string", "null"], "description": "Optional working directory" }
                },
                "required": ["title", "prompt"]
            }
        },
        {
            "name": "task_list",
            "description": "List active (and optionally completed) background tasks.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_completed": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "task_status",
            "description": "Return detailed status, latest progress, and summary for a specific task_id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string" }
                },
                "required": ["task_id"]
            }
        },
        {
            "name": "task_steer",
            "description": "Send a follow-up clarification/steering instruction to a running background task.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string" },
                    "instruction": { "type": "string" }
                },
                "required": ["task_id", "instruction"]
            }
        },
        {
            "name": "task_cancel",
            "description": "Cancel and interrupt a running background task.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string" }
                },
                "required": ["task_id"]
            }
        },
        {
            "name": "phone_notify",
            "description": "Send a push notification to the owner's phone via Bark (for links, shopping lists, recipes, summaries, codes, or reminders).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": ["string", "null"], "description": "Short notification title (defaults to ENGRAM)" },
                    "body": { "type": "string", "description": "Notification message text" },
                    "level": {
                        "type": ["string", "null"],
                        "enum": ["active", "time_sensitive", "passive", "critical", null],
                        "description": "Urgency level: active (default), time_sensitive, passive, or critical"
                    },
                    "url": { "type": ["string", "null"], "description": "Optional URL opened when tapping the notification" },
                    "copy": { "type": ["string", "null"], "description": "Optional text to copy to clipboard from the notification" },
                    "group": { "type": ["string", "null"], "description": "Optional notification group name" }
                },
                "required": ["body"]
            }
        },
        {
            "name": "calendar_list",
            "description": "List calendar events, optionally filtered by date/timestamp range and search query. Recurring events starting on or before 'to' are included.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "from": { "type": ["string", "null"], "description": "Optional lower bound (RFC3339 UTC/offset timestamp or YYYY-MM-DD)" },
                    "to": { "type": ["string", "null"], "description": "Optional upper bound (RFC3339 UTC/offset timestamp or YYYY-MM-DD)" },
                    "query": { "type": ["string", "null"], "description": "Optional case-insensitive substring filter across title, description, and location" }
                }
            }
        },
        {
            "name": "calendar_create",
            "description": "Create a new calendar event/reminder or a scheduled one-shot/recurring background AI task (set kind='ai_task' with task_prompt).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "Short event or AI task title" },
                    "start_at": { "type": "string", "description": "Start timestamp (RFC3339 with timezone, e.g. 2026-05-10T14:00:00+03:00 or Z) or YYYY-MM-DD when all_day=true (all-day AI tasks trigger at 09:00 local time)" },
                    "end_at": { "type": ["string", "null"], "description": "Optional end timestamp (RFC3339) or inclusive YYYY-MM-DD when all_day=true. For timed kind='ai_task', setting end_at after start_at defines a random execution window [start_at, end_at] (must be shorter than the recurrence interval if rrule is set); omit or leave null for an exact start_at trigger." },
                    "description": { "type": ["string", "null"], "description": "Optional comments, agenda, or notes" },
                    "all_day": { "type": "boolean", "default": false, "description": "True for all-day entries using YYYY-MM-DD dates" },
                    "rrule": { "type": ["string", "null"], "description": "Optional RFC 5545 recurrence rule (e.g. FREQ=DAILY or FREQ=WEEKLY;BYDAY=MO,WE)" },
                    "location": { "type": ["string", "null"], "description": "Optional place or meeting link" },
                    "color": { "type": ["string", "null"], "description": "Optional hex color (#RRGGBB) or preset (orange, blue, green, purple, red, yellow, teal, gray)" },
                    "kind": { "type": ["string", "null"], "enum": ["event", "ai_task", null], "description": "Entry type: 'event' (default reminder/event) or 'ai_task' (scheduled background AI task)" },
                    "task_prompt": { "type": ["string", "null"], "description": "Required instruction prompt executed by the background AI worker when kind='ai_task'" },
                    "enabled": { "type": "boolean", "default": true, "description": "Whether a scheduled ai_task is active (true) or paused (false)" }
                },
                "required": ["title", "start_at"]
            }
        },
        {
            "name": "calendar_update",
            "description": "Update an existing calendar event or scheduled AI task by id. Only provided fields are modified; pass null for optional fields (end_at, rrule, location, color, task_prompt) to clear them.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Calendar event UUID" },
                    "title": { "type": "string" },
                    "description": { "type": "string" },
                    "start_at": { "type": "string" },
                    "end_at": { "type": ["string", "null"], "description": "Optional end timestamp (RFC3339) or inclusive YYYY-MM-DD when all_day=true; pass null to clear. For timed kind='ai_task', setting end_at after start_at defines a random execution window [start_at, end_at] (re-rolls next_run_at); clearing reverts to exact start_at trigger." },
                    "all_day": { "type": "boolean" },
                    "rrule": { "type": ["string", "null"] },
                    "location": { "type": ["string", "null"] },
                    "color": { "type": ["string", "null"] },
                    "kind": { "type": "string", "enum": ["event", "ai_task"] },
                    "task_prompt": { "type": ["string", "null"] },
                    "enabled": { "type": "boolean" }
                },
                "required": ["id"]
            }
        },
        {
            "name": "calendar_delete",
            "description": "Delete a calendar event by id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Calendar event UUID" }
                },
                "required": ["id"]
            }
        }
    ])
}

pub struct CoreTasksHttpClient {
    base_url: String,
    admin_token: String,
    client: Client,
}

impl CoreTasksHttpClient {
    pub fn new(core_url: String, admin_token: String) -> anyhow::Result<Self> {
        let client = Client::builder().timeout(Duration::from_secs(15)).build()?;
        Ok(Self {
            base_url: core_url.trim_end_matches('/').to_string(),
            admin_token: admin_token.trim().to_string(),
            client,
        })
    }

    pub fn from_env() -> anyhow::Result<Self> {
        let admin_port = std::env::var("ENGRAM_ADMIN_HTTP_PORT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "8099".to_string());
        let core_url = std::env::var("ENGRAM_CORE_INTERNAL_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("http://127.0.0.1:{admin_port}"));
        let admin_token = std::env::var("ENGRAM_ADMIN_TOKEN").unwrap_or_default();
        Self::new(core_url, admin_token)
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if self.admin_token.is_empty() {
            req
        } else {
            req.bearer_auth(&self.admin_token)
        }
    }

    async fn decode_json_response(resp: reqwest::Response) -> anyhow::Result<Value> {
        let status = resp.status();
        let text = resp.text().await?;
        match serde_json::from_str::<Value>(&text) {
            Ok(val) => {
                if !status.is_success() && val.get("ok").is_none() {
                    Ok(json!({ "ok": false, "status": status.as_u16(), "error": val }))
                } else {
                    Ok(val)
                }
            }
            Err(_) if !status.is_success() => {
                anyhow::bail!("HTTP {}: {}", status.as_u16(), text.trim())
            }
            Err(err) => Err(err.into()),
        }
    }

    fn validate_path_id(id: &str) -> anyhow::Result<&str> {
        let clean = id.trim();
        if clean.is_empty()
            || !clean
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            anyhow::bail!("Invalid calendar event id");
        }
        Ok(clean)
    }

    pub async fn spawn(&self, title: &str, prompt: &str, cwd: Option<&str>) -> anyhow::Result<Value> {
        let resp = self
            .apply_auth(self.client.post(format!("{}/api/tasks/spawn", self.base_url)))
            .json(&json!({ "title": title, "prompt": prompt, "cwd": cwd }))
            .send()
            .await?;
        Ok(resp.json().await?)
    }

    pub async fn list_tasks(&self, include_completed: bool) -> anyhow::Result<Value> {
        let flag = if include_completed { "1" } else { "0" };
        let resp = self
            .apply_auth(
                self.client
                    .get(format!("{}/api/tasks?include_completed={flag}", self.base_url)),
            )
            .send()
            .await?;
        Ok(resp.json().await?)
    }

    pub async fn status(&self, task_id: &str) -> anyhow::Result<Value> {
        let resp = self
            .apply_auth(
                self.client
                    .get(format!("{}/api/tasks/{task_id}", self.base_url)),
            )
            .send()
            .await?;
        Ok(resp.json().await?)
    }

    pub async fn steer(&self, task_id: &str, instruction: &str) -> anyhow::Result<Value> {
        let resp = self
            .apply_auth(
                self.client
                    .post(format!("{}/api/tasks/{task_id}/steer", self.base_url)),
            )
            .json(&json!({ "instruction": instruction }))
            .send()
            .await?;
        Ok(resp.json().await?)
    }

    pub async fn cancel(&self, task_id: &str) -> anyhow::Result<Value> {
        let resp = self
            .apply_auth(
                self.client
                    .post(format!("{}/api/tasks/{task_id}/cancel", self.base_url)),
            )
            .send()
            .await?;
        Ok(resp.json().await?)
    }

    pub async fn phone_notify(
        &self,
        title: Option<&str>,
        body: &str,
        level: Option<&str>,
        url: Option<&str>,
        copy: Option<&str>,
        group: Option<&str>,
    ) -> anyhow::Result<Value> {
        let resp = self
            .apply_auth(self.client.post(format!("{}/api/notify/send", self.base_url)))
            .json(&json!({
                "title": title,
                "body": body,
                "level": level,
                "url": url,
                "copy": copy,
                "group": group,
            }))
            .send()
            .await?;
        Self::decode_json_response(resp).await
    }

    pub async fn calendar_list(
        &self,
        from: Option<&str>,
        to: Option<&str>,
        query: Option<&str>,
    ) -> anyhow::Result<Value> {
        let mut params: Vec<(&str, &str)> = Vec::new();
        if let Some(f) = from.map(str::trim).filter(|s| !s.is_empty()) {
            params.push(("from", f));
        }
        if let Some(t) = to.map(str::trim).filter(|s| !s.is_empty()) {
            params.push(("to", t));
        }
        if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
            params.push(("query", q));
        }
        let resp = self
            .apply_auth(
                self.client
                    .get(format!("{}/api/calendar/events", self.base_url))
                    .query(&params),
            )
            .send()
            .await?;
        Self::decode_json_response(resp).await
    }

    pub async fn calendar_create(&self, payload: Value) -> anyhow::Result<Value> {
        let resp = self
            .apply_auth(
                self.client
                    .post(format!("{}/api/calendar/events", self.base_url)),
            )
            .json(&payload)
            .send()
            .await?;
        Self::decode_json_response(resp).await
    }

    pub async fn calendar_update(&self, id: &str, payload: Value) -> anyhow::Result<Value> {
        let clean_id = Self::validate_path_id(id)?;
        let resp = self
            .apply_auth(
                self.client
                    .patch(format!("{}/api/calendar/events/{clean_id}", self.base_url)),
            )
            .json(&payload)
            .send()
            .await?;
        Self::decode_json_response(resp).await
    }

    pub async fn calendar_delete(&self, id: &str) -> anyhow::Result<Value> {
        let clean_id = Self::validate_path_id(id)?;
        let resp = self
            .apply_auth(
                self.client
                    .delete(format!("{}/api/calendar/events/{clean_id}", self.base_url)),
            )
            .send()
            .await?;
        Self::decode_json_response(resp).await
    }
}

#[derive(Clone)]
pub struct TasksMcpServer {
    backend: Arc<CoreTasksHttpClient>,
}

impl TasksMcpServer {
    pub fn new(backend: Arc<CoreTasksHttpClient>) -> Self {
        Self { backend }
    }

    pub async fn handle_rpc(&self, msg: Value) -> Option<Value> {
        let req_id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        if method == "notifications/initialized" {
            return None;
        }
        if method == "initialize" {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION },
                    "capabilities": { "tools": {} }
                }
            }));
        }
        if method == "tools/list" {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": { "tools": tools_spec() }
            }));
        }
        if method == "tools/call" {
            let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            return Some(match self.call_tool(tool_name, &args).await {
                Ok(res) => {
                    let is_err = !res.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
                    json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "content": [{ "type": "text", "text": serde_json::to_string(&res).unwrap_or_default() }],
                            "isError": is_err
                        }
                    })
                }
                Err(err) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "content": [{ "type": "text", "text": json!({ "ok": false, "error": err.to_string() }).to_string() }],
                        "isError": true
                    }
                }),
            });
        }

        let id = req_id?;
        Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("Method not found: {method}") }
        }))
    }

    async fn call_tool(&self, name: &str, args: &Value) -> anyhow::Result<Value> {
        match name {
            "task_spawn" => {
                let title = args
                    .get("title")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'title'"))?;
                let prompt = args
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'prompt'"))?;
                let cwd = args.get("cwd").and_then(|v| v.as_str());
                self.backend.spawn(title, prompt, cwd).await
            }
            "task_list" => {
                let include = args
                    .get("include_completed")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                self.backend.list_tasks(include).await
            }
            "task_status" => {
                let task_id = args
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'task_id'"))?;
                self.backend.status(task_id).await
            }
            "task_steer" => {
                let task_id = args
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'task_id'"))?;
                let instruction = args
                    .get("instruction")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'instruction'"))?;
                self.backend.steer(task_id, instruction).await
            }
            "task_cancel" => {
                let task_id = args
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'task_id'"))?;
                self.backend.cancel(task_id).await
            }
            "phone_notify" => {
                let body = args
                    .get("body")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'body'"))?;
                let title = args.get("title").and_then(|v| v.as_str());
                let level = args.get("level").and_then(|v| v.as_str());
                let url = args.get("url").and_then(|v| v.as_str());
                let copy = args.get("copy").and_then(|v| v.as_str());
                let group = args.get("group").and_then(|v| v.as_str());
                self.backend
                    .phone_notify(title, body, level, url, copy, group)
                    .await
            }
            "calendar_list" => {
                let from = args.get("from").and_then(|v| v.as_str());
                let to = args.get("to").and_then(|v| v.as_str());
                let query = args.get("query").and_then(|v| v.as_str());
                self.backend.calendar_list(from, to, query).await
            }
            "calendar_create" => {
                let title = args
                    .get("title")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'title'"))?;
                let start_at = args
                    .get("start_at")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'start_at'"))?;
                let mut body = serde_json::Map::new();
                body.insert("title".to_string(), Value::String(title.to_string()));
                body.insert("start_at".to_string(), Value::String(start_at.to_string()));
                body.insert("created_by".to_string(), Value::String("ai".to_string()));
                if let Some(desc) = args.get("description").and_then(|v| v.as_str()) {
                    body.insert("description".to_string(), Value::String(desc.to_string()));
                }
                if let Some(v) = args.get("end_at") {
                    body.insert("end_at".to_string(), v.clone());
                }
                if let Some(v) = args.get("all_day").and_then(|v| v.as_bool()) {
                    body.insert("all_day".to_string(), Value::Bool(v));
                }
                if let Some(v) = args.get("rrule") {
                    body.insert("rrule".to_string(), v.clone());
                }
                if let Some(v) = args.get("location") {
                    body.insert("location".to_string(), v.clone());
                }
                if let Some(v) = args.get("color") {
                    body.insert("color".to_string(), v.clone());
                }
                if let Some(v) = args.get("kind").and_then(|v| v.as_str()) {
                    body.insert("kind".to_string(), Value::String(v.to_string()));
                }
                if let Some(v) = args.get("task_prompt") {
                    body.insert("task_prompt".to_string(), v.clone());
                }
                if let Some(v) = args.get("enabled").and_then(|v| v.as_bool()) {
                    body.insert("enabled".to_string(), Value::Bool(v));
                }
                self.backend.calendar_create(Value::Object(body)).await
            }
            "calendar_update" => {
                let id = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'id'"))?;
                let mut body = serde_json::Map::new();
                for key in [
                    "title",
                    "description",
                    "start_at",
                    "end_at",
                    "all_day",
                    "rrule",
                    "location",
                    "color",
                    "kind",
                    "task_prompt",
                    "enabled",
                ] {
                    if let Some(v) = args.get(key) {
                        body.insert(key.to_string(), v.clone());
                    }
                }
                self.backend.calendar_update(id, Value::Object(body)).await
            }
            "calendar_delete" => {
                let id = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'id'"))?;
                self.backend.calendar_delete(id).await
            }
            other => Err(anyhow::anyhow!("Unknown tool: {other}")),
        }
    }

    pub async fn run_stdio(&self) -> anyhow::Result<()> {
        let mut reader = BufReader::new(tokio::io::stdin());
        let mut stdout = tokio::io::stdout();
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).await?;
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if let Some(resp) = self.handle_rpc(msg).await {
                let mut out = serde_json::to_string(&resp)?;
                out.push('\n');
                stdout.write_all(out.as_bytes()).await?;
                stdout.flush().await?;
            }
        }
        Ok(())
    }

    pub fn build_http_router(&self) -> Router {
        Router::new()
            .route("/healthz", get(handle_healthz))
            .route("/mcp", post(handle_mcp))
            .with_state(self.clone())
    }
}

async fn handle_healthz() -> Response {
    Json(json!({ "status": "ok", "server": SERVER_NAME })).into_response()
}

async fn handle_mcp(State(srv): State<TasksMcpServer>, Json(payload): Json<Value>) -> Response {
    match srv.handle_rpc(payload).await {
        Some(resp) => Json(resp).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}
