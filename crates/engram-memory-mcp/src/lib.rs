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

pub const SERVER_NAME: &str = "engram-memory-mcp";
pub const SERVER_VERSION: &str = "0.1.0";
pub const PROTOCOL_VERSION: &str = "2024-11-05";

pub fn tools_spec() -> Value {
    json!([
        {
            "name": "memory_search",
            "description": "Search ENGRAM's Qdrant semantic memory graph (Topics, Episodes/Conversations, Facts, and Owner Profile) using weighted concepts and 1-hop graph relationships. Call proactively before guessing or saying 'не знаю'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Natural-language query or key concepts in Russian/English (e.g. 'настройка баса акустика комнаты', 'утренний кофе джаз')"
                    },
                    "limit": {
                        "type": "integer",
                        "default": 8,
                        "minimum": 1,
                        "maximum": 25
                    },
                    "group": {
                        "type": ["string", "null"],
                        "description": "Optional filter: 'topic', 'episode', 'memory', or 'profile'"
                    },
                    "include_neighbors": {
                        "type": "boolean",
                        "default": true,
                        "description": "Include 1-hop weighted graph neighbors for each hit"
                    }
                },
                "required": ["query"]
            }
        },
        {
            "name": "memory_get_node",
            "description": "Read the full content, conversation transcript (for episodes), concept weights, and weighted graph links of a specific memory node by id (e.g. 'topic:zvuk-i-dsp', 'memory:bass-60hz', 'episode:...', 'profile:owner').",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Node ID returned by memory_search" }
                },
                "required": ["id"]
            }
        },
        {
            "name": "memory_upsert",
            "description": "Immediately save or update a durable Fact ('memory') or Topic ('topic') in Qdrant with GPT-assigned importance, semantic concept weights (0.1..1.0), and weighted graph edges.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": ["string", "null"], "description": "Optional stable ID like 'memory:filter-coffee' or 'topic:music'" },
                    "group": { "type": "string", "enum": ["memory", "topic", "profile"], "default": "memory" },
                    "title": { "type": "string", "description": "Concise human-readable Russian title" },
                    "summary": { "type": "string", "description": "Clear 1-2 sentence summary of the fact or topic" },
                    "body": { "type": "string", "description": "Optional detailed notes" },
                    "importance": { "type": "number", "minimum": 0.05, "maximum": 1.0, "default": 0.8 },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "concepts": {
                        "type": "object",
                        "additionalProperties": { "type": "number" },
                        "description": "Map of 5-10 lowercase semantic concepts/synonyms to numeric weights 0.1..1.0 for Qdrant sparse indexing"
                    },
                    "edges": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "target": { "type": "string" },
                                "weight": { "type": "number", "minimum": 0.05, "maximum": 1.0 },
                                "relation": { "type": "string" }
                            },
                            "required": ["target"]
                        }
                    },
                    "supersedes": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "IDs of older facts replaced/invalidated by this new fact"
                    }
                },
                "required": ["title", "summary"]
            }
        },
        {
            "name": "memory_link",
            "description": "Create or update a weighted semantic relationship edge between two memory graph nodes in Qdrant.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source": { "type": "string" },
                    "target": { "type": "string" },
                    "weight": { "type": "number", "minimum": 0.05, "maximum": 1.0, "default": 0.85 },
                    "relation": { "type": "string", "description": "Short Russian label for the relationship (e.g. 'относится к теме', 'решает проблему')" }
                },
                "required": ["source", "target", "relation"]
            }
        }
    ])
}

pub struct CoreMemoryHttpClient {
    base_url: String,
    admin_token: String,
    client: Client,
}

impl CoreMemoryHttpClient {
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

    pub async fn search(&self, args: &Value) -> anyhow::Result<Value> {
        let resp = self
            .apply_auth(self.client.post(format!("{}/api/memory/search", self.base_url)))
            .json(args)
            .send()
            .await?;
        Ok(resp.json().await?)
    }

    pub async fn get_node(&self, id: &str) -> anyhow::Result<Value> {
        let mut url = url::Url::parse(&format!("{}/api/memory/note", self.base_url))?;
        url.query_pairs_mut().append_pair("path", id);
        let resp = self
            .apply_auth(self.client.get(url))
            .send()
            .await?;
        Ok(resp.json().await?)
    }

    pub async fn upsert(&self, args: &Value) -> anyhow::Result<Value> {
        let resp = self
            .apply_auth(self.client.post(format!("{}/api/memory/upsert", self.base_url)))
            .json(args)
            .send()
            .await?;
        Ok(resp.json().await?)
    }

    pub async fn link(&self, args: &Value) -> anyhow::Result<Value> {
        let resp = self
            .apply_auth(self.client.post(format!("{}/api/memory/link", self.base_url)))
            .json(args)
            .send()
            .await?;
        Ok(resp.json().await?)
    }
}

#[derive(Clone)]
pub struct MemoryMcpServer {
    backend: Arc<CoreMemoryHttpClient>,
}

impl MemoryMcpServer {
    pub fn new(backend: Arc<CoreMemoryHttpClient>) -> Self {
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
            "memory_search" => {
                let _ = args
                    .get("query")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'query'"))?;
                self.backend.search(args).await
            }
            "memory_get_node" => {
                let id = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'id'"))?;
                self.backend.get_node(id).await
            }
            "memory_upsert" => {
                let _ = args
                    .get("title")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'title'"))?;
                self.backend.upsert(args).await
            }
            "memory_link" => {
                let _ = args
                    .get("source")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'source'"))?;
                let _ = args
                    .get("target")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'target'"))?;
                self.backend.link(args).await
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

async fn handle_mcp(State(srv): State<MemoryMcpServer>, Json(payload): Json<Value>) -> Response {
    match srv.handle_rpc(payload).await {
        Some(resp) => Json(resp).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}
