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
        Ok(resp.json().await?)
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
