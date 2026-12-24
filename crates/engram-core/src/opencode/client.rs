use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::config::{OpenCodeConfig, SecretString};
use crate::dialogue::policy::ChoiceBlockFilter;
use crate::state::{
    ChoiceOption, StateStore, ThinkingStepKind, TranscriptChoices, UserInputQuestion,
};

#[derive(Debug, Clone, thiserror::Error)]
#[error("OpenCode API error (status {status}): {message}")]
pub struct OpenCodeError {
    pub status: u16,
    pub message: String,
    pub data: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct OpenCodeApprovalRequest {
    pub request_id: String,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub command: String,
    pub reason: String,
    pub raw_params: Value,
}

#[derive(Debug, Clone)]
pub struct ApprovalDecision {
    pub approved: bool,
    pub reason: String,
}

impl ApprovalDecision {
    pub fn reply_value(&self) -> &'static str {
        if self.approved {
            "once"
        } else {
            "reject"
        }
    }
}

#[derive(Debug, Clone)]
pub struct OpenCodeUserInputRequest {
    pub request_id: String,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub questions: Vec<UserInputQuestion>,
    pub raw_params: Value,
}

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
pub type DeltaCallback = Arc<dyn Fn(String, Option<String>, String) -> BoxFuture<()> + Send + Sync>;
pub type AgentMessageCompletedCallback =
    Arc<dyn Fn(String, Option<String>, Option<String>) -> BoxFuture<()> + Send + Sync>;
pub type AgentChoicesCallback =
    Arc<dyn Fn(String, Option<String>, TranscriptChoices) -> BoxFuture<()> + Send + Sync>;
pub type TurnStartedCallback =
    Arc<dyn Fn(String, Option<String>) -> BoxFuture<()> + Send + Sync>;
pub type TurnCompletedCallback =
    Arc<dyn Fn(String, Option<String>, Value) -> BoxFuture<()> + Send + Sync>;
pub type ItemStartedCallback =
    Arc<dyn Fn(String, Option<String>, Value) -> BoxFuture<()> + Send + Sync>;
pub type ReasoningDeltaCallback =
    Arc<dyn Fn(String, Option<String>, String) -> BoxFuture<()> + Send + Sync>;
pub type CommandOutputDeltaCallback =
    Arc<dyn Fn(String, Option<String>, String) -> BoxFuture<()> + Send + Sync>;
pub type ToolProgressCallback =
    Arc<dyn Fn(String, Option<String>, String) -> BoxFuture<()> + Send + Sync>;
pub type ReasoningCompletedCallback =
    Arc<dyn Fn(String, Option<String>, String) -> BoxFuture<()> + Send + Sync>;
pub type ToolCompletedCallback =
    Arc<dyn Fn(String, Option<String>, String, String) -> BoxFuture<()> + Send + Sync>;
pub type TokenUsageCallback =
    Arc<dyn Fn(String, Option<String>, ThreadTokenUsage) -> BoxFuture<()> + Send + Sync>;
pub type SessionCompactedCallback =
    Arc<dyn Fn(String, Option<String>) -> BoxFuture<()> + Send + Sync>;
pub type DisconnectedCallback = Arc<dyn Fn(String) -> BoxFuture<()> + Send + Sync>;
pub type UserInputCallback =
    Arc<dyn Fn(OpenCodeUserInputRequest) -> BoxFuture<HashMap<String, Vec<String>>> + Send + Sync>;
pub type ApprovalCallback =
    Arc<dyn Fn(OpenCodeApprovalRequest) -> BoxFuture<ApprovalDecision> + Send + Sync>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThreadTokenUsage {
    pub last_input_tokens: u64,
    pub last_cached_input_tokens: u64,
    pub last_output_tokens: u64,
    pub last_total_tokens: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub model_context_window: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct StartedItemInfo {
    pub item_id: String,
    pub kind: ThinkingStepKind,
    pub label: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PromptDelivery {
    #[default]
    Steer,
    Queue,
}

impl PromptDelivery {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Steer => "steer",
            Self::Queue => "queue",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PromptOptions {
    pub delivery: PromptDelivery,
    pub model: Option<String>,
    pub system: Option<String>,
    pub reasoning_effort: Option<String>,
    pub reasoning_summary: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct OpenCodeServerInfo {
    pub version: Option<String>,
    pub directory: Option<String>,
    pub raw: Value,
}

#[derive(Debug, Clone)]
pub struct OpenCodeSseEvent {
    pub event: Option<String>,
    pub id: Option<String>,
    pub data: Value,
}

const INTERNAL_RECONNECTED_EVENT: &str = "_engram_sse_reconnected";

#[async_trait]
pub trait OpenCodeBackend: Send + Sync + 'static {
    async fn start(&self) -> Result<OpenCodeServerInfo>;
    async fn stop(&self) -> Result<()>;
    async fn info(&self) -> Result<OpenCodeServerInfo>;
    async fn create_session(
        &self,
        title: Option<&str>,
        cwd: Option<&str>,
        system: Option<&str>,
    ) -> Result<String>;
    async fn get_session(&self, session_id: &str) -> Result<Value>;
    async fn delete_session(&self, session_id: &str) -> Result<()>;
    async fn list_messages(&self, session_id: &str) -> Result<Vec<Value>>;
    async fn prompt(&self, session_id: &str, text: &str, opts: PromptOptions) -> Result<String>;
    async fn interrupt(&self, session_id: &str) -> Result<Value>;
    async fn compact(&self, session_id: &str) -> Result<Value>;
    async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        decision: &ApprovalDecision,
    ) -> Result<Value>;
    async fn reply_form(
        &self,
        session_id: &str,
        request_id: &str,
        answers: &HashMap<String, Vec<String>>,
    ) -> Result<Value>;
    async fn list_skills(&self) -> Result<Value>;
    async fn subscribe_events(&self) -> Result<mpsc::UnboundedReceiver<OpenCodeSseEvent>>;
}

pub async fn terminate_child(child: &mut Child, grace: Duration) {
    if let Ok(Some(_)) = child.try_wait() {
        return;
    }
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    match tokio::time::timeout(grace, child.wait()).await {
        Ok(_) => {}
        Err(_) => {
            warn!("Child process did not exit on SIGTERM; sending SIGKILL.");
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

pub fn find_binary_in_path(bin: &str) -> Option<PathBuf> {
    let p = Path::new(bin);
    if p.components().count() > 1 {
        return p.is_file().then(|| p.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Incremental parser for Server-Sent Events (SSE) byte streams.
#[derive(Default)]
pub struct SseFrameParser {
    line_buf: Vec<u8>,
    event_name: Option<String>,
    event_id: Option<String>,
    data_lines: Vec<String>,
}

impl SseFrameParser {
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<OpenCodeSseEvent> {
        let mut events = Vec::new();
        for &b in bytes {
            if b == b'\n' {
                if self.line_buf.last() == Some(&b'\r') {
                    self.line_buf.pop();
                }
                let line = String::from_utf8_lossy(&self.line_buf).into_owned();
                self.line_buf.clear();
                if let Some(ev) = self.process_line(&line) {
                    events.push(ev);
                }
            } else {
                self.line_buf.push(b);
            }
        }
        events
    }

    pub fn finish(&mut self) -> Option<OpenCodeSseEvent> {
        if !self.line_buf.is_empty() {
            if self.line_buf.last() == Some(&b'\r') {
                self.line_buf.pop();
            }
            let line = String::from_utf8_lossy(&self.line_buf).into_owned();
            self.line_buf.clear();
            let _ = self.process_line(&line);
        }
        self.flush_frame()
    }

    fn process_line(&mut self, line: &str) -> Option<OpenCodeSseEvent> {
        if line.is_empty() {
            return self.flush_frame();
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, raw_val) = match line.split_once(':') {
            Some((k, v)) => (k, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => {
                if !raw_val.is_empty() {
                    self.event_name = Some(raw_val.to_string());
                }
            }
            "id" => {
                if !raw_val.is_empty() {
                    self.event_id = Some(raw_val.to_string());
                }
            }
            "data" => {
                self.data_lines.push(raw_val.to_string());
            }
            _ => {}
        }
        None
    }

    fn flush_frame(&mut self) -> Option<OpenCodeSseEvent> {
        if self.data_lines.is_empty() {
            self.event_name = None;
            return None;
        }
        let raw_data = self.data_lines.join("\n");
        self.data_lines.clear();
        let event = self.event_name.take();
        let id = self.event_id.clone();

        let trimmed = raw_data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return None;
        }
        let data = match serde_json::from_str::<Value>(trimmed) {
            Ok(v) => v,
            Err(_) => json!({ "raw": trimmed }),
        };
        Some(OpenCodeSseEvent { event, id, data })
    }
}

pub struct ManagedHttpOpenCodeBackend {
    config: OpenCodeConfig,
    extra_env: HashMap<String, String>,
    http: reqwest::Client,
    sse_http: reqwest::Client,
    server_url: std::sync::RwLock<String>,
    password: std::sync::RwLock<String>,
    running: Arc<AtomicBool>,
    child: Mutex<Option<Child>>,
    io_tasks: Mutex<Vec<JoinHandle<()>>>,
    sse_task: Mutex<Option<JoinHandle<()>>>,
}

impl ManagedHttpOpenCodeBackend {
    pub fn new(config: OpenCodeConfig, extra_env: HashMap<String, String>) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            .build()
            .expect("reqwest client");
        let sse_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .expect("reqwest SSE client");
        let initial_url = config.resolved_server_url();
        let initial_password = config.server_password.expose().trim().to_string();
        Self {
            config,
            extra_env,
            http,
            sse_http,
            server_url: std::sync::RwLock::new(initial_url),
            password: std::sync::RwLock::new(initial_password),
            running: Arc::new(AtomicBool::new(false)),
            child: Mutex::new(None),
            io_tasks: Mutex::new(Vec::new()),
            sse_task: Mutex::new(None),
        }
    }

    fn base_url(&self) -> String {
        self.server_url.read().unwrap().clone()
    }

    fn current_password(&self) -> String {
        self.password.read().unwrap().clone()
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let pw = self.current_password();
        if pw.is_empty() {
            req
        } else {
            req.basic_auth("opencode", Some(pw))
        }
    }

    async fn parse_json_response(resp: reqwest::Response) -> Result<Value> {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let parsed = serde_json::from_str::<Value>(&body).ok();
            let msg = parsed
                .as_ref()
                .and_then(|v| {
                    v.get("error")
                        .and_then(|e| e.as_str().or_else(|| e.get("message").and_then(|m| m.as_str())))
                        .or_else(|| v.get("message").and_then(|m| m.as_str()))
                })
                .map(ToString::to_string)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if body.trim().is_empty() {
                        format!("HTTP {}", status.as_u16())
                    } else {
                        body.chars().take(300).collect()
                    }
                });
            return Err(OpenCodeError {
                status: status.as_u16(),
                message: msg,
                data: parsed,
            }
            .into());
        }
        if body.trim().is_empty() {
            return Ok(json!({ "ok": true }));
        }
        Ok(serde_json::from_str::<Value>(&body).unwrap_or_else(|_| json!({ "raw": body })))
    }
}

#[async_trait]
impl OpenCodeBackend for ManagedHttpOpenCodeBackend {
    async fn start(&self) -> Result<OpenCodeServerInfo> {
        let managed = self.config.transport != "http";
        let base_url = self.config.resolved_server_url();
        *self.server_url.write().unwrap() = base_url.clone();

        if managed {
            std::fs::create_dir_all(&self.config.workdir)?;
            std::fs::create_dir_all(&self.config.opencode_home)?;
            let xdg_config = self.config.opencode_home.join("config");
            let xdg_data = self.config.opencode_home.join("data");
            std::fs::create_dir_all(&xdg_config)?;
            std::fs::create_dir_all(&xdg_data)?;

            let pw = if self.config.server_password.is_empty() {
                Uuid::new_v4().simple().to_string()
            } else {
                self.config.server_password.expose().trim().to_string()
            };
            *self.password.write().unwrap() = pw.clone();

            let port_str = self.config.port.to_string();
            let config_path = self.config.config_json_path();
            info!(
                target: "engram_core::opencode::server",
                bin = %self.config.bin_path,
                port = self.config.port,
                workdir = %self.config.workdir.display(),
                config = %config_path.display(),
                "Starting managed opencode serve process"
            );

            let mut cmd = Command::new(&self.config.bin_path);
            cmd.args(["serve", "--hostname", "127.0.0.1", "--port", &port_str])
                .current_dir(&self.config.workdir)
                .env("OPENCODE_CONFIG", &config_path)
                .env("XDG_CONFIG_HOME", &xdg_config)
                .env("XDG_DATA_HOME", &xdg_data)
                .env("OPENCODE_DISABLE_MODELS_FETCH", "1")
                .env("OPENCODE_DISABLE_CLAUDE_CODE_SKILLS", "1")
                .env("OPENCODE_PASSWORD", &pw)
                .env("OPENCODE_SERVER_PASSWORD", &pw)
                .envs(&self.extra_env)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            if !self.config.api_key.is_empty() {
                cmd.env("OPENCODE_PROVIDER_API_KEY", self.config.api_key.expose());
            } else {
                cmd.env_remove("OPENCODE_PROVIDER_API_KEY");
            }

            let mut child = cmd.spawn()?;
            let mut tasks = Vec::new();
            if let Some(stdout) = child.stdout.take() {
                tasks.push(tokio::spawn(async move {
                    let mut reader = BufReader::new(stdout);
                    let mut line = String::new();
                    while let Ok(n) = reader.read_line(&mut line).await {
                        if n == 0 {
                            break;
                        }
                        let trimmed = line.trim_end();
                        if !trimmed.is_empty() {
                            info!(target: "engram_core::opencode::server", "{trimmed}");
                        }
                        line.clear();
                    }
                }));
            }
            if let Some(stderr) = child.stderr.take() {
                tasks.push(tokio::spawn(async move {
                    let mut reader = BufReader::new(stderr);
                    let mut line = String::new();
                    while let Ok(n) = reader.read_line(&mut line).await {
                        if n == 0 {
                            break;
                        }
                        let trimmed = line.trim_end();
                        if !trimmed.is_empty() {
                            warn!(target: "engram_core::opencode::server", "{trimmed}");
                        }
                        line.clear();
                    }
                }));
            }
            *self.child.lock().await = Some(child);
            *self.io_tasks.lock().await = tasks;
        }

        // Poll GET /api/info until ready or timeout.
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if managed {
                if let Some(child) = self.child.lock().await.as_mut() {
                    if let Ok(Some(exit)) = child.try_wait() {
                        return Err(anyhow!(
                            "opencode serve exited prematurely with status {exit}"
                        ));
                    }
                }
            }
            let last_err = match self.info().await {
                Ok(info) => {
                    self.running.store(true, Ordering::SeqCst);
                    return Ok(info);
                }
                Err(err) => err.to_string(),
            };
            if Instant::now() >= deadline {
                let _ = self.stop().await;
                return Err(anyhow!(
                    "Timed out waiting for OpenCode /api/info at {base_url}: {last_err}"
                ));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    async fn stop(&self) -> Result<()> {
        self.running.store(false, Ordering::SeqCst);
        if let Some(h) = self.sse_task.lock().await.take() {
            h.abort();
            let _ = h.await;
        }
        if let Some(mut child) = self.child.lock().await.take() {
            terminate_child(&mut child, Duration::from_secs(5)).await;
        }
        for h in self.io_tasks.lock().await.drain(..) {
            h.abort();
            let _ = h.await;
        }
        Ok(())
    }

    async fn info(&self) -> Result<OpenCodeServerInfo> {
        let url = format!("{}/api/info", self.base_url());
        let resp = self.apply_auth(self.http.get(&url)).send().await?;
        let raw = Self::parse_json_response(resp).await?;
        Ok(OpenCodeServerInfo {
            version: raw
                .get("version")
                .and_then(|v| v.as_str())
                .map(ToString::to_string),
            directory: raw
                .get("directory")
                .or_else(|| raw.get("cwd"))
                .and_then(|v| v.as_str())
                .map(ToString::to_string),
            raw,
        })
    }

    async fn create_session(
        &self,
        title: Option<&str>,
        cwd: Option<&str>,
        system: Option<&str>,
    ) -> Result<String> {
        let url = format!("{}/api/session", self.base_url());
        let mut body = serde_json::Map::new();
        if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
            body.insert("title".to_string(), Value::String(t.to_string()));
        }
        if let Some(dir) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
            body.insert("directory".to_string(), Value::String(dir.to_string()));
        }
        if let Some(sys) = system.map(str::trim).filter(|s| !s.is_empty()) {
            body.insert("system".to_string(), Value::String(sys.to_string()));
        }
        let resp = self
            .apply_auth(self.http.post(&url))
            .json(&Value::Object(body))
            .send()
            .await?;
        let raw = Self::parse_json_response(resp).await?;
        extract_session_id(&raw).ok_or_else(|| anyhow!("Unexpected /api/session response: {raw}"))
    }

    async fn get_session(&self, session_id: &str) -> Result<Value> {
        let url = format!("{}/api/session/{session_id}", self.base_url());
        let resp = self.apply_auth(self.http.get(&url)).send().await?;
        Self::parse_json_response(resp).await
    }

    async fn delete_session(&self, session_id: &str) -> Result<()> {
        let url = format!("{}/api/session/{session_id}", self.base_url());
        let resp = self.apply_auth(self.http.delete(&url)).send().await?;
        let _ = Self::parse_json_response(resp).await?;
        Ok(())
    }

    async fn list_messages(&self, session_id: &str) -> Result<Vec<Value>> {
        let url = format!("{}/api/session/{session_id}/message", self.base_url());
        let resp = self.apply_auth(self.http.get(&url)).send().await?;
        let raw = Self::parse_json_response(resp).await?;
        if let Some(arr) = raw.as_array() {
            return Ok(arr.clone());
        }
        if let Some(arr) = raw.get("messages").and_then(|v| v.as_array()) {
            return Ok(arr.clone());
        }
        if let Some(arr) = raw.get("data").and_then(|v| v.as_array()) {
            return Ok(arr.clone());
        }
        Ok(Vec::new())
    }

    async fn prompt(&self, session_id: &str, text: &str, opts: PromptOptions) -> Result<String> {
        let url = format!("{}/api/session/{session_id}/prompt", self.base_url());
        let mut body = serde_json::Map::new();
        body.insert("text".to_string(), Value::String(text.to_string()));
        body.insert(
            "delivery".to_string(),
            Value::String(opts.delivery.as_str().to_string()),
        );
        if let Some(model) = opts.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            body.insert("model".to_string(), Value::String(model.to_string()));
        }
        if let Some(sys) = opts.system.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            body.insert("system".to_string(), Value::String(sys.to_string()));
        }
        if let Some(eff) = opts
            .reasoning_effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body.insert("reasoningEffort".to_string(), Value::String(eff.to_string()));
        }
        if let Some(sum) = opts
            .reasoning_summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body.insert(
                "reasoningSummary".to_string(),
                Value::String(sum.to_string()),
            );
        }

        let resp = self
            .apply_auth(self.http.post(&url))
            .json(&Value::Object(body))
            .send()
            .await?;
        let raw = Self::parse_json_response(resp).await?;
        let turn_id = raw
            .get("id")
            .or_else(|| raw.get("messageID"))
            .or_else(|| raw.get("turnId"))
            .or_else(|| raw.pointer("/info/id"))
            .or_else(|| raw.pointer("/message/id"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("turn-{}", &Uuid::new_v4().simple().to_string()[..8]));
        Ok(turn_id)
    }

    async fn interrupt(&self, session_id: &str) -> Result<Value> {
        let url = format!(
            "{}/api/session/{session_id}/interrupt?resume=false",
            self.base_url()
        );
        let resp = self
            .apply_auth(self.http.post(&url))
            .json(&json!({}))
            .send()
            .await?;
        Self::parse_json_response(resp).await
    }

    async fn compact(&self, session_id: &str) -> Result<Value> {
        let url = format!("{}/api/session/{session_id}/compact", self.base_url());
        let resp = self
            .apply_auth(self.http.post(&url))
            .json(&json!({}))
            .send()
            .await?;
        Self::parse_json_response(resp).await
    }

    async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        decision: &ApprovalDecision,
    ) -> Result<Value> {
        let payload = json!({
            "reply": decision.reply_value(),
            "decision": if decision.approved { "allow" } else { "deny" },
            "sessionID": session_id,
            "reason": decision.reason,
        });
        let primary = format!("{}/api/permission/{request_id}/reply", self.base_url());
        let resp = self
            .apply_auth(self.http.post(&primary))
            .json(&payload)
            .send()
            .await?;
        if resp.status().as_u16() == 404 {
            let fallback = format!(
                "{}/api/session/{session_id}/permission/{request_id}/reply",
                self.base_url()
            );
            let resp2 = self
                .apply_auth(self.http.post(&fallback))
                .json(&payload)
                .send()
                .await?;
            return Self::parse_json_response(resp2).await;
        }
        Self::parse_json_response(resp).await
    }

    async fn reply_form(
        &self,
        session_id: &str,
        request_id: &str,
        answers: &HashMap<String, Vec<String>>,
    ) -> Result<Value> {
        let payload = json!({
            "sessionID": session_id,
            "answers": answers,
        });
        let primary = format!("{}/api/form/{request_id}/reply", self.base_url());
        let resp = self
            .apply_auth(self.http.post(&primary))
            .json(&payload)
            .send()
            .await?;
        if resp.status().as_u16() == 404 {
            let fallback = format!("{}/api/question/{request_id}/reply", self.base_url());
            let resp2 = self
                .apply_auth(self.http.post(&fallback))
                .json(&payload)
                .send()
                .await?;
            return Self::parse_json_response(resp2).await;
        }
        Self::parse_json_response(resp).await
    }

    async fn list_skills(&self) -> Result<Value> {
        let primary = format!("{}/api/skill", self.base_url());
        let resp = self.apply_auth(self.http.get(&primary)).send().await?;
        if resp.status().as_u16() == 404 {
            let fallback = format!("{}/api/skills", self.base_url());
            let resp2 = self.apply_auth(self.http.get(&fallback)).send().await?;
            if resp2.status().as_u16() == 404 {
                return Ok(json!({ "skills": [] }));
            }
            return Self::parse_json_response(resp2).await;
        }
        Self::parse_json_response(resp).await
    }

    async fn subscribe_events(&self) -> Result<mpsc::UnboundedReceiver<OpenCodeSseEvent>> {
        let (tx, rx) = mpsc::unbounded_channel();
        let sse_http = self.sse_http.clone();
        let base_url = self.base_url();
        let password = self.current_password();
        let running = Arc::clone(&self.running);

        let handle = tokio::spawn(async move {
            let url = format!("{base_url}/api/event");
            let mut backoff_ms = 250u64;
            let mut connected_once = false;

            while running.load(Ordering::SeqCst) {
                let mut req = sse_http
                    .get(&url)
                    .header("Accept", "text/event-stream")
                    .header("Cache-Control", "no-cache");
                if !password.is_empty() {
                    req = req.basic_auth("opencode", Some(&password));
                }

                match req.send().await {
                    Ok(resp) if resp.status().is_success() => {
                        backoff_ms = 250;
                        if connected_once {
                            let _ = tx.send(OpenCodeSseEvent {
                                event: Some(INTERNAL_RECONNECTED_EVENT.to_string()),
                                id: None,
                                data: json!({}),
                            });
                        }
                        connected_once = true;

                        let mut parser = SseFrameParser::default();
                        let mut stream = resp.bytes_stream();
                        while running.load(Ordering::SeqCst) {
                            match stream.next().await {
                                Some(Ok(chunk)) => {
                                    // Non-blocking push only — never await callbacks in the SSE reader.
                                    for ev in parser.push_bytes(&chunk) {
                                        if tx.send(ev).is_err() {
                                            return;
                                        }
                                    }
                                }
                                Some(Err(err)) => {
                                    warn!("OpenCode SSE stream error: {err}");
                                    break;
                                }
                                None => {
                                    if let Some(ev) = parser.finish() {
                                        let _ = tx.send(ev);
                                    }
                                    debug!("OpenCode SSE stream ended; will reconnect if still running");
                                    break;
                                }
                            }
                        }
                    }
                    Ok(resp) => {
                        warn!(
                            "OpenCode SSE endpoint returned HTTP {}; retrying in {}ms",
                            resp.status().as_u16(),
                            backoff_ms
                        );
                    }
                    Err(err) => {
                        warn!("OpenCode SSE connect failed: {err}; retrying in {backoff_ms}ms");
                    }
                }

                if !running.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(5_000);
            }
        });

        if let Some(prev) = self.sse_task.lock().await.replace(handle) {
            prev.abort();
        }
        Ok(rx)
    }
}

#[derive(Debug, Clone)]
pub struct RecordedMockPrompt {
    pub session_id: String,
    pub text: String,
    pub opts: PromptOptions,
}

#[derive(Default)]
struct MockBackendState {
    sessions: HashMap<String, Value>,
    deleted_sessions: Vec<String>,
    prompts: Vec<RecordedMockPrompt>,
    interrupts: Vec<String>,
    compactions: Vec<String>,
    permission_replies: Vec<(String, String, ApprovalDecision)>,
    form_replies: Vec<(String, String, HashMap<String, Vec<String>>)>,
    messages: HashMap<String, Vec<Value>>,
    skills: Value,
    next_reply: Option<String>,
    event_tx: Option<mpsc::UnboundedSender<OpenCodeSseEvent>>,
}

/// Deterministic in-memory `OpenCodeBackend` for unit tests and `mock_mode: true`.
pub struct InMemoryMockOpenCodeBackend {
    auto_reply: bool,
    seq: AtomicU64,
    state: Mutex<MockBackendState>,
}

impl InMemoryMockOpenCodeBackend {
    pub fn new(auto_reply: bool) -> Arc<Self> {
        Arc::new(Self {
            auto_reply,
            seq: AtomicU64::new(1),
            state: Mutex::new(MockBackendState {
                skills: json!({ "skills": [] }),
                ..Default::default()
            }),
        })
    }

    pub async fn emit_event(&self, event: OpenCodeSseEvent) {
        if let Some(tx) = self.state.lock().await.event_tx.as_ref() {
            let _ = tx.send(event);
        }
    }

    pub async fn emit_reconnected(&self) {
        self.emit_event(OpenCodeSseEvent {
            event: Some(INTERNAL_RECONNECTED_EVENT.to_string()),
            id: None,
            data: json!({}),
        })
        .await;
    }

    pub async fn set_next_reply(&self, text: impl Into<String>) {
        self.state.lock().await.next_reply = Some(text.into());
    }

    pub async fn set_session_messages(&self, session_id: &str, messages: Vec<Value>) {
        self.state
            .lock()
            .await
            .messages
            .insert(session_id.to_string(), messages);
    }

    pub async fn recorded_prompts(&self) -> Vec<RecordedMockPrompt> {
        self.state.lock().await.prompts.clone()
    }

    pub async fn recorded_interrupts(&self) -> Vec<String> {
        self.state.lock().await.interrupts.clone()
    }

    pub async fn recorded_compactions(&self) -> Vec<String> {
        self.state.lock().await.compactions.clone()
    }

    pub async fn recorded_permission_replies(&self) -> Vec<(String, String, ApprovalDecision)> {
        self.state.lock().await.permission_replies.clone()
    }

    pub async fn recorded_form_replies(&self) -> Vec<(String, String, HashMap<String, Vec<String>>)> {
        self.state.lock().await.form_replies.clone()
    }
}

#[async_trait]
impl OpenCodeBackend for InMemoryMockOpenCodeBackend {
    async fn start(&self) -> Result<OpenCodeServerInfo> {
        self.info().await
    }

    async fn stop(&self) -> Result<()> {
        self.state.lock().await.event_tx = None;
        Ok(())
    }

    async fn info(&self) -> Result<OpenCodeServerInfo> {
        Ok(OpenCodeServerInfo {
            version: Some("mock-2.0".to_string()),
            directory: Some("/workspace".to_string()),
            raw: json!({ "version": "mock-2.0", "ok": true }),
        })
    }

    async fn create_session(
        &self,
        title: Option<&str>,
        cwd: Option<&str>,
        system: Option<&str>,
    ) -> Result<String> {
        let id = format!("ses_mock_{}", self.seq.fetch_add(1, Ordering::SeqCst));
        self.state.lock().await.sessions.insert(
            id.clone(),
            json!({
                "id": id,
                "title": title.unwrap_or(""),
                "directory": cwd.unwrap_or("/workspace"),
                "system": system.unwrap_or(""),
            }),
        );
        Ok(id)
    }

    async fn get_session(&self, session_id: &str) -> Result<Value> {
        self.state
            .lock()
            .await
            .sessions
            .get(session_id)
            .cloned()
            .ok_or_else(|| {
                OpenCodeError {
                    status: 404,
                    message: format!("Session not found: {session_id}"),
                    data: None,
                }
                .into()
            })
    }

    async fn delete_session(&self, session_id: &str) -> Result<()> {
        let mut g = self.state.lock().await;
        g.sessions.remove(session_id);
        g.deleted_sessions.push(session_id.to_string());
        Ok(())
    }

    async fn list_messages(&self, session_id: &str) -> Result<Vec<Value>> {
        Ok(self
            .state
            .lock()
            .await
            .messages
            .get(session_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn prompt(&self, session_id: &str, text: &str, opts: PromptOptions) -> Result<String> {
        let turn_id = format!("msg_mock_{}", self.seq.fetch_add(1, Ordering::SeqCst));
        let (tx_opt, reply_text) = {
            let mut g = self.state.lock().await;
            g.prompts.push(RecordedMockPrompt {
                session_id: session_id.to_string(),
                text: text.to_string(),
                opts,
            });
            let reply = g
                .next_reply
                .take()
                .unwrap_or_else(|| format!("Mock OpenCode response to: {}", truncate_chars(text, 80)));
            (g.event_tx.clone(), reply)
        };

        if self.auto_reply {
            if let Some(tx) = tx_opt {
                let sid = session_id.to_string();
                let tid = turn_id.clone();
                tokio::spawn(async move {
                    let _ = tx.send(OpenCodeSseEvent {
                        event: Some("message.part.updated".to_string()),
                        id: None,
                        data: json!({
                            "type": "message.part.updated",
                            "properties": {
                                "sessionID": sid,
                                "messageID": tid,
                                "part": {
                                    "id": format!("part-{tid}"),
                                    "type": "text",
                                    "text": reply_text,
                                },
                                "delta": reply_text,
                            }
                        }),
                    });
                    let _ = tx.send(OpenCodeSseEvent {
                        event: Some("session.idle".to_string()),
                        id: None,
                        data: json!({
                            "type": "session.idle",
                            "properties": {
                                "sessionID": sid,
                            }
                        }),
                    });
                });
            }
        }
        Ok(turn_id)
    }

    async fn interrupt(&self, session_id: &str) -> Result<Value> {
        self.state
            .lock()
            .await
            .interrupts
            .push(session_id.to_string());
        Ok(json!({ "ok": true, "sessionID": session_id }))
    }

    async fn compact(&self, session_id: &str) -> Result<Value> {
        self.state
            .lock()
            .await
            .compactions
            .push(session_id.to_string());
        Ok(json!({ "ok": true, "sessionID": session_id }))
    }

    async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        decision: &ApprovalDecision,
    ) -> Result<Value> {
        self.state.lock().await.permission_replies.push((
            session_id.to_string(),
            request_id.to_string(),
            decision.clone(),
        ));
        Ok(json!({ "ok": true }))
    }

    async fn reply_form(
        &self,
        session_id: &str,
        request_id: &str,
        answers: &HashMap<String, Vec<String>>,
    ) -> Result<Value> {
        self.state.lock().await.form_replies.push((
            session_id.to_string(),
            request_id.to_string(),
            answers.clone(),
        ));
        Ok(json!({ "ok": true }))
    }

    async fn list_skills(&self) -> Result<Value> {
        Ok(self.state.lock().await.skills.clone())
    }

    async fn subscribe_events(&self) -> Result<mpsc::UnboundedReceiver<OpenCodeSseEvent>> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.state.lock().await.event_tx = Some(tx);
        Ok(rx)
    }
}

struct ApprovalConfig {
    callback: ApprovalCallback,
    inner_timeout_sec: Option<f64>,
}

struct ActiveSessionTurn {
    turn_id: Option<String>,
    baseline_assistant_ids: HashSet<String>,
    seen_message_ids: HashSet<String>,
    completed_message_ids: HashSet<String>,
    text_by_part: HashMap<String, String>,
    reasoning_by_part: HashMap<String, String>,
    started_tools: HashSet<String>,
    completed_tools: HashSet<String>,
    choice_filter: ChoiceBlockFilter,
    visible_text: String,
    has_unflushed_text: bool,
    choices_emitted: bool,
    turn_started_emitted: bool,
}

impl ActiveSessionTurn {
    fn new(turn_id: Option<String>) -> Self {
        Self {
            turn_id,
            baseline_assistant_ids: HashSet::new(),
            seen_message_ids: HashSet::new(),
            completed_message_ids: HashSet::new(),
            text_by_part: HashMap::new(),
            reasoning_by_part: HashMap::new(),
            started_tools: HashSet::new(),
            completed_tools: HashSet::new(),
            choice_filter: ChoiceBlockFilter::new(),
            visible_text: String::new(),
            has_unflushed_text: false,
            choices_emitted: false,
            turn_started_emitted: false,
        }
    }
}

type TurnWaiterMap = Arc<Mutex<HashMap<String, oneshot::Sender<Result<String, String>>>>>;

pub struct OpenCodeClient {
    config: OpenCodeConfig,
    runtime_api_key: std::sync::RwLock<SecretString>,
    runtime_workspace_id: std::sync::RwLock<String>,
    state: Option<StateStore>,
    backend: Mutex<Option<Arc<dyn OpenCodeBackend>>>,
    owns_backend: bool,
    lifecycle_lock: Mutex<()>,
    started: Arc<AtomicBool>,
    authenticated: Arc<AtomicBool>,
    account_info: Arc<std::sync::RwLock<String>>,
    extra_env: std::sync::RwLock<HashMap<String, String>>,
    session_instructions: Mutex<HashMap<String, String>>,
    active_turns: Arc<Mutex<HashMap<String, ActiveSessionTurn>>>,
    known_assistant_ids: Arc<Mutex<HashMap<String, HashSet<String>>>>,
    turn_waiters: TurnWaiterMap,
    dispatcher_task: Mutex<Option<JoinHandle<()>>>,
    delta_callbacks: Arc<Mutex<Vec<DeltaCallback>>>,
    agent_message_completed_callbacks: Arc<Mutex<Vec<AgentMessageCompletedCallback>>>,
    agent_choices_callbacks: Arc<Mutex<Vec<AgentChoicesCallback>>>,
    turn_started_callbacks: Arc<Mutex<Vec<TurnStartedCallback>>>,
    turn_completed_callbacks: Arc<Mutex<Vec<TurnCompletedCallback>>>,
    item_started_callbacks: Arc<Mutex<Vec<ItemStartedCallback>>>,
    reasoning_delta_callbacks: Arc<Mutex<Vec<ReasoningDeltaCallback>>>,
    command_output_delta_callbacks: Arc<Mutex<Vec<CommandOutputDeltaCallback>>>,
    tool_progress_callbacks: Arc<Mutex<Vec<ToolProgressCallback>>>,
    reasoning_completed_callbacks: Arc<Mutex<Vec<ReasoningCompletedCallback>>>,
    tool_completed_callbacks: Arc<Mutex<Vec<ToolCompletedCallback>>>,
    token_usage_callbacks: Arc<Mutex<Vec<TokenUsageCallback>>>,
    session_compacted_callbacks: Arc<Mutex<Vec<SessionCompactedCallback>>>,
    disconnect_callbacks: Arc<Mutex<Vec<DisconnectedCallback>>>,
    approval_handler: Arc<Mutex<Option<ApprovalConfig>>>,
    user_input_handler: Arc<Mutex<Option<UserInputCallback>>>,
    tool_timers: Arc<Mutex<HashMap<String, JoinHandle<()>>>>,
}

impl OpenCodeClient {
    pub fn new(
        config: OpenCodeConfig,
        state: Option<StateStore>,
        backend: Option<Arc<dyn OpenCodeBackend>>,
    ) -> Arc<Self> {
        let owns_backend = backend.is_none();
        let initial_api_key = config.api_key.clone();
        let initial_workspace_id = config.workspace_id.clone();
        Arc::new(Self {
            config,
            runtime_api_key: std::sync::RwLock::new(initial_api_key),
            runtime_workspace_id: std::sync::RwLock::new(initial_workspace_id),
            state,
            backend: Mutex::new(backend),
            owns_backend,
            lifecycle_lock: Mutex::new(()),
            started: Arc::new(AtomicBool::new(false)),
            authenticated: Arc::new(AtomicBool::new(false)),
            account_info: Arc::new(std::sync::RwLock::new(String::new())),
            extra_env: std::sync::RwLock::new(HashMap::new()),
            session_instructions: Mutex::new(HashMap::new()),
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            known_assistant_ids: Arc::new(Mutex::new(HashMap::new())),
            turn_waiters: Arc::new(Mutex::new(HashMap::new())),
            dispatcher_task: Mutex::new(None),
            delta_callbacks: Arc::new(Mutex::new(Vec::new())),
            agent_message_completed_callbacks: Arc::new(Mutex::new(Vec::new())),
            agent_choices_callbacks: Arc::new(Mutex::new(Vec::new())),
            turn_started_callbacks: Arc::new(Mutex::new(Vec::new())),
            turn_completed_callbacks: Arc::new(Mutex::new(Vec::new())),
            item_started_callbacks: Arc::new(Mutex::new(Vec::new())),
            reasoning_delta_callbacks: Arc::new(Mutex::new(Vec::new())),
            command_output_delta_callbacks: Arc::new(Mutex::new(Vec::new())),
            tool_progress_callbacks: Arc::new(Mutex::new(Vec::new())),
            reasoning_completed_callbacks: Arc::new(Mutex::new(Vec::new())),
            tool_completed_callbacks: Arc::new(Mutex::new(Vec::new())),
            token_usage_callbacks: Arc::new(Mutex::new(Vec::new())),
            session_compacted_callbacks: Arc::new(Mutex::new(Vec::new())),
            disconnect_callbacks: Arc::new(Mutex::new(Vec::new())),
            approval_handler: Arc::new(Mutex::new(None)),
            user_input_handler: Arc::new(Mutex::new(None)),
            tool_timers: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn set_extra_env(&self, env: HashMap<String, String>) {
        *self.extra_env.write().unwrap() = env;
    }

    pub fn is_connected(&self) -> bool {
        self.started.load(Ordering::SeqCst)
    }

    pub fn is_authenticated(&self) -> bool {
        self.authenticated.load(Ordering::SeqCst)
    }

    pub fn config(&self) -> &OpenCodeConfig {
        &self.config
    }

    pub fn effective_config(&self) -> OpenCodeConfig {
        let mut cfg = self.config.clone();
        cfg.api_key = self.runtime_api_key.read().unwrap().clone();
        cfg.workspace_id = self.runtime_workspace_id.read().unwrap().clone();
        cfg
    }

    pub fn update_credentials(&self, api_key: Option<String>, workspace_id: Option<String>) {
        if let Some(key) = api_key {
            *self.runtime_api_key.write().unwrap() = SecretString::secret(key.trim());
        }
        if let Some(ws) = workspace_id {
            *self.runtime_workspace_id.write().unwrap() = ws.trim().to_string();
        }
    }

    pub fn is_mock_mode(&self) -> bool {
        self.config.mock_mode
    }

    pub fn account_info(&self) -> String {
        self.account_info.read().unwrap().clone()
    }

    pub async fn on_agent_delta(&self, cb: DeltaCallback) {
        self.delta_callbacks.lock().await.push(cb);
    }

    pub async fn on_agent_message_completed(&self, cb: AgentMessageCompletedCallback) {
        self.agent_message_completed_callbacks.lock().await.push(cb);
    }

    pub async fn on_agent_choices(&self, cb: AgentChoicesCallback) {
        self.agent_choices_callbacks.lock().await.push(cb);
    }

    pub async fn on_turn_started(&self, cb: TurnStartedCallback) {
        self.turn_started_callbacks.lock().await.push(cb);
    }

    pub async fn on_turn_completed(&self, cb: TurnCompletedCallback) {
        self.turn_completed_callbacks.lock().await.push(cb);
    }

    pub async fn on_item_started(&self, cb: ItemStartedCallback) {
        self.item_started_callbacks.lock().await.push(cb);
    }

    pub async fn on_reasoning_delta(&self, cb: ReasoningDeltaCallback) {
        self.reasoning_delta_callbacks.lock().await.push(cb);
    }

    pub async fn on_command_output_delta(&self, cb: CommandOutputDeltaCallback) {
        self.command_output_delta_callbacks.lock().await.push(cb);
    }

    pub async fn on_tool_progress(&self, cb: ToolProgressCallback) {
        self.tool_progress_callbacks.lock().await.push(cb);
    }

    pub async fn on_reasoning_completed(&self, cb: ReasoningCompletedCallback) {
        self.reasoning_completed_callbacks.lock().await.push(cb);
    }

    pub async fn on_tool_completed(&self, cb: ToolCompletedCallback) {
        self.tool_completed_callbacks.lock().await.push(cb);
    }

    pub async fn on_token_usage(&self, cb: TokenUsageCallback) {
        self.token_usage_callbacks.lock().await.push(cb);
    }

    pub async fn on_session_compacted(&self, cb: SessionCompactedCallback) {
        self.session_compacted_callbacks.lock().await.push(cb);
    }

    pub async fn on_disconnected(&self, cb: DisconnectedCallback) {
        self.disconnect_callbacks.lock().await.push(cb);
    }

    pub async fn set_approval_handler(&self, cb: ApprovalCallback, inner_timeout_sec: Option<f64>) {
        *self.approval_handler.lock().await = Some(ApprovalConfig {
            callback: cb,
            inner_timeout_sec,
        });
    }

    pub async fn set_user_input_handler(&self, cb: UserInputCallback) {
        *self.user_input_handler.lock().await = Some(cb);
    }

    async fn notify_disconnected(&self, reason: &str) {
        let waiters: Vec<_> = self.turn_waiters.lock().await.drain().collect();
        for (_, tx) in waiters {
            let _ = tx.send(Err(format!("OpenCode disconnected: {reason}")));
        }
        let cbs = self.disconnect_callbacks.lock().await.clone();
        for cb in cbs {
            cb(reason.to_string()).await;
        }
    }

    async fn active_backend(&self) -> Result<Arc<dyn OpenCodeBackend>> {
        if !self.is_connected() {
            return Err(anyhow!("OpenCodeClient is not connected"));
        }
        self.backend
            .lock()
            .await
            .clone()
            .ok_or_else(|| anyhow!("OpenCodeClient backend is not initialized"))
    }

    pub async fn start(self: &Arc<Self>) -> Result<bool> {
        if let Some(st) = &self.state {
            st.set_opencode_transport(&self.config.transport);
        }

        let has_injected_backend = self.backend.lock().await.is_some();
        let backend: Arc<dyn OpenCodeBackend> = {
            let mut guard = self.backend.lock().await;
            if let Some(b) = guard.as_ref() {
                Arc::clone(b)
            } else if self.config.mock_mode {
                let mock: Arc<dyn OpenCodeBackend> = InMemoryMockOpenCodeBackend::new(true);
                *guard = Some(Arc::clone(&mock));
                mock
            } else {
                if self.config.transport != "http"
                    && find_binary_in_path(&self.config.bin_path).is_none()
                {
                    let msg = format!(
                        "OpenCode binary '{}' not found on PATH; running degraded without OpenCode server.",
                        self.config.bin_path
                    );
                    warn!("{msg}");
                    *self.account_info.write().unwrap() = String::new();
                    if let Some(st) = &self.state {
                        st.set_opencode_state(false, false, "missing_binary", "");
                        st.set_service_health("opencode-server", "offline", msg);
                    }
                    return Ok(false);
                }
                let extra_env = self.extra_env.read().unwrap().clone();
                let built: Arc<dyn OpenCodeBackend> =
                    Arc::new(ManagedHttpOpenCodeBackend::new(self.effective_config(), extra_env));
                *guard = Some(Arc::clone(&built));
                built
            }
        };

        let server_info = backend.start().await?;
        let event_rx = backend.subscribe_events().await?;
        self.started.store(true, Ordering::SeqCst);

        let eff_cfg = self.effective_config();
        let is_mock = eff_cfg.mock_mode && !has_injected_backend;
        let authed = is_mock
            || has_injected_backend
            || eff_cfg.transport == "http"
            || !eff_cfg.api_key.is_empty();
        self.authenticated.store(authed, Ordering::SeqCst);

        let acct_info = if is_mock {
            "Mock · OpenCode".to_string()
        } else {
            let provider = if self.config.provider.trim().is_empty() {
                "qwen"
            } else {
                self.config.provider.trim()
            };
            format!("{provider} · {}", self.config.working_model)
        };
        *self.account_info.write().unwrap() = acct_info.clone();

        if let Some(st) = &self.state {
            let status = if is_mock {
                "mock"
            } else if authed {
                "ready"
            } else {
                "missing_api_key"
            };
            st.set_opencode_state(true, authed, status, acct_info);
            let health_status = if is_mock {
                "mock"
            } else if authed {
                "ok"
            } else {
                "degraded"
            };
            let ver = server_info
                .version
                .as_deref()
                .map(|v| format!(" v{v}"))
                .unwrap_or_default();
            let detail = if is_mock {
                "Running in ENGRAM_OPENCODE_MOCK mode".to_string()
            } else if authed {
                format!(
                    "Connected ({}{ver}), model={}",
                    self.config.transport,
                    self.config.full_working_model_id()
                )
            } else {
                "Connected, awaiting OPENCODE_API_KEY / DASHSCOPE_API_KEY".to_string()
            };
            st.set_service_health("opencode-server", health_status, detail);
        }

        let this = Arc::clone(self);
        let backend_ref = Arc::clone(&backend);
        *self.dispatcher_task.lock().await = Some(tokio::spawn(async move {
            this.event_dispatch_loop(event_rx, backend_ref).await;
        }));

        Ok(true)
    }

    pub async fn reconnect(self: &Arc<Self>) -> Result<bool> {
        let _guard = self.lifecycle_lock.lock().await;
        self.stop().await;
        if self.owns_backend {
            *self.backend.lock().await = None;
        }
        self.start().await
    }

    pub async fn stop(&self) {
        let was_started = self.started.swap(false, Ordering::SeqCst);
        {
            let mut timers = self.tool_timers.lock().await;
            for (_, h) in timers.drain() {
                h.abort();
            }
        }
        if let Some(h) = self.dispatcher_task.lock().await.take() {
            h.abort();
            let _ = h.await;
        }
        self.active_turns.lock().await.clear();
        self.known_assistant_ids.lock().await.clear();
        if let Some(b) = self.backend.lock().await.as_ref() {
            let _ = b.stop().await;
        }
        if let Some(st) = &self.state {
            st.set_opencode_state(false, self.is_authenticated(), "stopped", self.account_info());
            st.set_service_health("opencode-server", "offline", "Stopped");
        }
        if was_started {
            self.notify_disconnected("OpenCodeClient stopped").await;
        }
    }

    pub async fn create_session(
        &self,
        instructions: &str,
        cwd: Option<&str>,
        title: Option<&str>,
    ) -> Result<String> {
        let backend = self.active_backend().await?;
        let cwd_owned = cwd
            .map(ToString::to_string)
            .unwrap_or_else(|| self.config.workdir.to_string_lossy().to_string());
        let sys = (!instructions.trim().is_empty()).then_some(instructions);
        let session_id = backend
            .create_session(title, Some(&cwd_owned), sys)
            .await?;
        if let Some(s) = sys {
            self.session_instructions
                .lock()
                .await
                .insert(session_id.clone(), s.to_string());
        }
        Ok(session_id)
    }

    pub async fn resume_session(&self, session_id: &str, instructions: &str) -> Result<String> {
        let backend = self.active_backend().await?;
        let raw = backend.get_session(session_id).await?;
        let resolved_id = extract_session_id(&raw).unwrap_or_else(|| session_id.to_string());
        if !instructions.trim().is_empty() {
            self.session_instructions
                .lock()
                .await
                .insert(resolved_id.clone(), instructions.to_string());
        }
        Ok(resolved_id)
    }

    pub async fn delete_session(&self, session_id: &str) -> Result<()> {
        let backend = self.active_backend().await?;
        self.session_instructions.lock().await.remove(session_id);
        self.active_turns.lock().await.remove(session_id);
        self.known_assistant_ids.lock().await.remove(session_id);
        backend.delete_session(session_id).await
    }

    pub async fn send_prompt(
        &self,
        session_id: &str,
        user_text: &str,
        mut opts: PromptOptions,
    ) -> Result<String> {
        let backend = self.active_backend().await?;
        if opts.model.as_deref().map(str::trim).is_none_or(str::is_empty) {
            opts.model = Some(self.config.full_working_model_id());
        }
        if opts.system.is_none() {
            opts.system = self.session_instructions.lock().await.get(session_id).cloned();
        }
        if opts
            .reasoning_effort
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
            && !self.config.interactive_effort.trim().is_empty()
        {
            opts.reasoning_effort = Some(self.config.interactive_effort.clone());
        }
        if opts
            .reasoning_summary
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
            && !self.config.reasoning_summary.trim().is_empty()
        {
            opts.reasoning_summary = Some(self.config.reasoning_summary.clone());
        }

        // Snapshot pre-existing assistant message IDs before POST so SSE reconnect recovery
        // never finalizes this turn with a previous turn's completed message.
        let mut baseline_assistant_ids = self
            .known_assistant_ids
            .lock()
            .await
            .get(session_id)
            .cloned()
            .unwrap_or_default();
        if let Ok(existing_messages) = backend.list_messages(session_id).await {
            for msg in &existing_messages {
                if message_role(msg) == "assistant" {
                    if let Some(id) = message_id(msg) {
                        baseline_assistant_ids.insert(id);
                    }
                }
            }
        }

        // Register active turn state BEFORE issuing HTTP POST so fast SSE events never race.
        {
            let mut turns = self.active_turns.lock().await;
            let mut turn = ActiveSessionTurn::new(None);
            turn.baseline_assistant_ids = baseline_assistant_ids;
            turns.insert(session_id.to_string(), turn);
        }

        let turn_id = match backend.prompt(session_id, user_text, opts).await {
            Ok(tid) => tid,
            Err(err) => {
                self.active_turns.lock().await.remove(session_id);
                return Err(err);
            }
        };

        let should_emit_started = {
            let mut turns = self.active_turns.lock().await;
            if let Some(turn) = turns.get_mut(session_id) {
                if turn.turn_id.is_none() {
                    turn.turn_id = Some(turn_id.clone());
                }
                if !turn.turn_started_emitted {
                    turn.turn_started_emitted = true;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if should_emit_started {
            let cbs = self.turn_started_callbacks.lock().await.clone();
            for cb in cbs {
                cb(session_id.to_string(), Some(turn_id.clone())).await;
            }
        }
        Ok(turn_id)
    }

    pub async fn steer_session(&self, session_id: &str, instruction: &str) -> Result<String> {
        self.send_prompt(
            session_id,
            instruction,
            PromptOptions {
                delivery: PromptDelivery::Steer,
                ..Default::default()
            },
        )
        .await
    }

    pub async fn queue_prompt(
        &self,
        session_id: &str,
        user_text: &str,
        model: Option<&str>,
    ) -> Result<String> {
        self.send_prompt(
            session_id,
            user_text,
            PromptOptions {
                delivery: PromptDelivery::Queue,
                model: model.map(ToString::to_string),
                ..Default::default()
            },
        )
        .await
    }

    pub async fn interrupt_session(&self, session_id: &str) -> Result<Value> {
        let backend = self.active_backend().await?;
        let res = backend.interrupt(session_id).await?;
        self.cancel_tool_timers_for_session(session_id).await;
        Ok(res)
    }

    pub async fn compact_session(&self, session_id: &str) -> Result<Value> {
        let backend = self.active_backend().await?;
        backend.compact(session_id).await
    }

    pub async fn list_skills(&self) -> Result<Value> {
        let backend = self.active_backend().await?;
        backend.list_skills().await
    }

    /// Sends a prompt to `session_id` and collects the completed visible assistant text.
    /// Registers the waiter before sending to eliminate races with fast mock/local SSE replies.
    pub async fn run_prompt_and_collect(
        &self,
        session_id: &str,
        prompt: &str,
        opts: PromptOptions,
        timeout: Duration,
    ) -> Result<String> {
        let (tx, rx) = oneshot::channel();
        self.turn_waiters
            .lock()
            .await
            .insert(session_id.to_string(), tx);

        if let Err(err) = self.send_prompt(session_id, prompt, opts).await {
            self.turn_waiters.lock().await.remove(session_id);
            return Err(err);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(text))) => Ok(text),
            Ok(Ok(Err(err))) => Err(anyhow!(err)),
            Ok(Err(_)) => Err(anyhow!("OpenCode turn waiter channel dropped")),
            Err(_) => {
                self.turn_waiters.lock().await.remove(session_id);
                let _ = self.interrupt_session(session_id).await;
                Err(anyhow!("OpenCode prompt timed out after {}s", timeout.as_secs()))
            }
        }
    }

    async fn cancel_tool_timers_for_session(&self, session_id: &str) {
        let prefix = format!("{session_id}:");
        let mut timers = self.tool_timers.lock().await;
        let matching: Vec<String> = timers
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        for k in matching {
            if let Some(h) = timers.remove(&k) {
                h.abort();
            }
        }
    }

    async fn event_dispatch_loop(
        self: Arc<Self>,
        mut event_rx: mpsc::UnboundedReceiver<OpenCodeSseEvent>,
        backend: Arc<dyn OpenCodeBackend>,
    ) {
        while let Some(ev) = event_rx.recv().await {
            if !self.is_connected() {
                break;
            }
            if ev.event.as_deref() == Some(INTERNAL_RECONNECTED_EVENT) {
                self.sync_active_turns_after_reconnect(&backend).await;
                continue;
            }
            self.dispatch_sse_event(ev, &backend).await;
        }

        if self.started.swap(false, Ordering::SeqCst) {
            let reason = "OpenCode SSE stream closed".to_string();
            {
                let mut timers = self.tool_timers.lock().await;
                for (_, h) in timers.drain() {
                    h.abort();
                }
            }
            if let Some(st) = &self.state {
                st.set_opencode_state(
                    false,
                    self.is_authenticated(),
                    "disconnected",
                    self.account_info(),
                );
                st.set_service_health("opencode-server", "offline", reason.clone());
            }
            self.notify_disconnected(&reason).await;
        }
    }

    async fn sync_active_turns_after_reconnect(&self, backend: &Arc<dyn OpenCodeBackend>) {
        let active_entries: Vec<(String, HashSet<String>)> = {
            let turns = self.active_turns.lock().await;
            turns
                .iter()
                .map(|(sid, turn)| (sid.clone(), turn.baseline_assistant_ids.clone()))
                .collect()
        };
        for (sid, baseline_ids) in active_entries {
            match backend.list_messages(&sid).await {
                Ok(messages) => {
                    // Only accept assistant messages strictly after the latest user message (if present)
                    // and not in the turn's pre-existing baseline.
                    let search_slice = match messages.iter().rposition(|m| message_role(m) == "user")
                    {
                        Some(user_idx) => &messages[user_idx + 1..],
                        None => &messages[..],
                    };
                    let Some(last_assistant) = search_slice.iter().rev().find(|m| {
                        if message_role(m) != "assistant" {
                            return false;
                        }
                        match message_id(m) {
                            Some(ref id) => !baseline_ids.contains(id),
                            None => true,
                        }
                    }) else {
                        continue;
                    };
                    let completed = last_assistant
                        .pointer("/info/time/completed")
                        .or_else(|| last_assistant.pointer("/time/completed"))
                        .is_some_and(|v| !v.is_null())
                        || last_assistant
                            .pointer("/info/finish")
                            .or_else(|| last_assistant.get("finish"))
                            .is_some_and(|v| !v.is_null());
                    if !completed {
                        continue;
                    }
                    let full_text = extract_message_text(last_assistant);
                    let turn_id = message_id(last_assistant);
                    info!(
                        session_id = %sid,
                        turn_id = ?turn_id,
                        "Recovered completed turn via message sync after SSE reconnect"
                    );
                    if !full_text.is_empty() {
                        let missing = {
                            let mut turns = self.active_turns.lock().await;
                            let turn = turns
                                .entry(sid.clone())
                                .or_insert_with(|| ActiveSessionTurn::new(turn_id.clone()));
                            let already = turn.visible_text.clone();
                            if full_text.len() > already.len() && full_text.starts_with(&already) {
                                Some(full_text[already.len()..].to_string())
                            } else if already.is_empty() {
                                Some(full_text)
                            } else {
                                None
                            }
                        };
                        if let Some(chunk) = missing {
                            self.handle_text_delta(&sid, turn_id.clone(), &chunk).await;
                        }
                    }
                    self.finalize_turn(&sid, turn_id, json!({ "synced": true }))
                        .await;
                }
                Err(err) => {
                    warn!(session_id = %sid, "Failed to sync messages after SSE reconnect: {err}");
                }
            }
        }
    }

    async fn dispatch_sse_event(
        self: &Arc<Self>,
        ev: OpenCodeSseEvent,
        backend: &Arc<dyn OpenCodeBackend>,
    ) {
        let ev_type = ev
            .data
            .get("type")
            .and_then(|v| v.as_str())
            .or(ev.event.as_deref())
            .unwrap_or("")
            .to_string();
        let props = ev
            .data
            .get("properties")
            .filter(|v| v.is_object())
            .unwrap_or(&ev.data);

        let session_id = extract_event_session_id(props)
            .or_else(|| extract_event_session_id(&ev.data))
            .unwrap_or_default();
        let turn_id = props
            .get("messageID")
            .or_else(|| props.get("messageId"))
            .or_else(|| props.get("turnId"))
            .or_else(|| props.pointer("/part/messageID"))
            .or_else(|| props.pointer("/info/id"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string);

        match ev_type.as_str() {
            "session.status" => {
                let status_type = props
                    .pointer("/status/type")
                    .or_else(|| props.get("status"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                match status_type {
                    "busy" | "running" => {
                        let emit = {
                            let mut turns = self.active_turns.lock().await;
                            let t = turns
                                .entry(session_id.clone())
                                .or_insert_with(|| ActiveSessionTurn::new(turn_id.clone()));
                            if !t.turn_started_emitted {
                                t.turn_started_emitted = true;
                                true
                            } else {
                                false
                            }
                        };
                        if emit {
                            let cbs = self.turn_started_callbacks.lock().await.clone();
                            for cb in cbs {
                                cb(session_id.clone(), turn_id.clone()).await;
                            }
                        }
                    }
                    "idle" => {
                        self.finalize_turn(&session_id, turn_id, props.clone()).await;
                    }
                    "error" => {
                        let err = props
                            .pointer("/status/error")
                            .or_else(|| props.get("error"))
                            .cloned()
                            .unwrap_or_else(|| json!("OpenCode session error"));
                        self.finalize_turn(&session_id, turn_id, json!({ "error": err }))
                            .await;
                    }
                    _ => {}
                }
            }
            "session.idle" => {
                self.finalize_turn(&session_id, turn_id, props.clone()).await;
            }
            "session.error" => {
                let err = props
                    .get("error")
                    .cloned()
                    .unwrap_or_else(|| json!("OpenCode session error"));
                self.finalize_turn(&session_id, turn_id, json!({ "error": err }))
                    .await;
            }
            "session.compacted" => {
                let cbs = self.session_compacted_callbacks.lock().await.clone();
                for cb in cbs {
                    cb(session_id.clone(), turn_id.clone()).await;
                }
            }
            "message.part.updated" | "message.part.delta" => {
                let part = props.get("part").unwrap_or(props);
                let part_type = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
                let part_id = part
                    .get("id")
                    .or_else(|| props.get("partID"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("part")
                    .to_string();

                match part_type {
                    "text" => {
                        let explicit_delta = props
                            .get("delta")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty());
                        let full_text = part.get("text").and_then(|v| v.as_str());
                        let delta_to_emit = {
                            let mut turns = self.active_turns.lock().await;
                            let turn = turns
                                .entry(session_id.clone())
                                .or_insert_with(|| ActiveSessionTurn::new(turn_id.clone()));
                            let prev = turn.text_by_part.entry(part_id).or_default();
                            if let Some(d) = explicit_delta {
                                if let Some(full) = full_text {
                                    *prev = full.to_string();
                                } else {
                                    prev.push_str(d);
                                }
                                Some(d.to_string())
                            } else if let Some(full) = full_text {
                                if full.len() > prev.len() && full.starts_with(prev.as_str()) {
                                    let diff = full[prev.len()..].to_string();
                                    *prev = full.to_string();
                                    Some(diff)
                                } else if prev.is_empty() && !full.is_empty() {
                                    *prev = full.to_string();
                                    Some(full.to_string())
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        };
                        if let Some(delta) = delta_to_emit {
                            self.handle_text_delta(&session_id, turn_id, &delta).await;
                        }
                    }
                    "reasoning" => {
                        let explicit_delta = props
                            .get("delta")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty());
                        let full_text = part
                            .get("text")
                            .or_else(|| part.get("summary"))
                            .and_then(|v| v.as_str());
                        let (started_now, delta_to_emit, full_snapshot) = {
                            let mut turns = self.active_turns.lock().await;
                            let turn = turns
                                .entry(session_id.clone())
                                .or_insert_with(|| ActiveSessionTurn::new(turn_id.clone()));
                            let is_new = !turn.reasoning_by_part.contains_key(&part_id);
                            let prev = turn.reasoning_by_part.entry(part_id.clone()).or_default();
                            let delta = if let Some(d) = explicit_delta {
                                if let Some(full) = full_text {
                                    *prev = full.to_string();
                                } else {
                                    prev.push_str(d);
                                }
                                Some(d.to_string())
                            } else if let Some(full) = full_text {
                                if full.len() > prev.len() && full.starts_with(prev.as_str()) {
                                    let diff = full[prev.len()..].to_string();
                                    *prev = full.to_string();
                                    Some(diff)
                                } else if prev.is_empty() && !full.is_empty() {
                                    *prev = full.to_string();
                                    Some(full.to_string())
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            (is_new, delta, prev.clone())
                        };
                        if started_now {
                            let item = json!({ "id": part_id, "type": "reasoning" });
                            let cbs = self.item_started_callbacks.lock().await.clone();
                            for cb in cbs {
                                cb(session_id.clone(), turn_id.clone(), item.clone()).await;
                            }
                        }
                        if let Some(delta) = delta_to_emit {
                            let cbs = self.reasoning_delta_callbacks.lock().await.clone();
                            for cb in cbs {
                                cb(session_id.clone(), turn_id.clone(), delta.clone()).await;
                            }
                        }
                        let is_done = part.pointer("/time/end").is_some_and(|v| !v.is_null())
                            || part.get("status").and_then(|v| v.as_str()) == Some("completed");
                        if is_done && !full_snapshot.trim().is_empty() {
                            let cbs = self.reasoning_completed_callbacks.lock().await.clone();
                            for cb in cbs {
                                cb(session_id.clone(), turn_id.clone(), full_snapshot.clone())
                                    .await;
                            }
                        }
                    }
                    "tool" | "tool-invocation" | "tool_call" => {
                        self.handle_tool_part(&session_id, turn_id, &part_id, part)
                            .await;
                    }
                    _ => {}
                }
            }
            "message.updated" | "message.completed" => {
                let info_obj = props.get("info").unwrap_or(props);
                if let Some(usage) = parse_session_token_usage(info_obj) {
                    let cbs = self.token_usage_callbacks.lock().await.clone();
                    for cb in cbs {
                        cb(session_id.clone(), turn_id.clone(), usage).await;
                    }
                }
                let role = info_obj.get("role").and_then(|v| v.as_str()).unwrap_or("");
                let completed = ev_type == "message.completed"
                    || info_obj
                        .pointer("/time/completed")
                        .is_some_and(|v| !v.is_null());
                if role == "assistant" && completed {
                    let msg_id = info_obj
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .or_else(|| turn_id.clone());
                    let full = extract_message_text(props);
                    if !full.is_empty() {
                        let (clean, parsed_choices) = extract_choices_from_text(&full);
                        let dedup_key = msg_id
                            .clone()
                            .unwrap_or_else(|| "__anonymous__".to_string());
                        let already_known = if let Some(ref id) = msg_id {
                            !self
                                .known_assistant_ids
                                .lock()
                                .await
                                .entry(session_id.clone())
                                .or_default()
                                .insert(id.clone())
                        } else {
                            false
                        };

                        let (should_emit_completed, trailing, choices_to_emit) = {
                            let mut turns = self.active_turns.lock().await;
                            if let Some(t) = turns.get_mut(&session_id) {
                                let first_for_turn = t.completed_message_ids.insert(dedup_key);
                                if already_known || !first_for_turn {
                                    (false, String::new(), None)
                                } else {
                                    if let Some(ref id) = msg_id {
                                        t.seen_message_ids.insert(id.clone());
                                    }
                                    let tail = t.choice_filter.finish();
                                    if !tail.is_empty() {
                                        t.visible_text.push_str(&tail);
                                    }
                                    if t.visible_text.is_empty() && !clean.is_empty() {
                                        t.visible_text = clean.clone();
                                    }
                                    t.has_unflushed_text = false;
                                    let ch = if !t.choices_emitted {
                                        let found =
                                            parsed_choices.or_else(|| t.choice_filter.choices());
                                        if found.is_some() {
                                            t.choices_emitted = true;
                                        }
                                        found
                                    } else {
                                        None
                                    };
                                    (true, tail, ch)
                                }
                            } else if already_known {
                                (false, String::new(), None)
                            } else {
                                (true, String::new(), parsed_choices)
                            }
                        };

                        if should_emit_completed {
                            if !trailing.is_empty() {
                                let cbs = self.delta_callbacks.lock().await.clone();
                                for cb in cbs {
                                    cb(session_id.clone(), turn_id.clone(), trailing.clone()).await;
                                }
                            }
                            if let Some(ch) = choices_to_emit {
                                let cbs = self.agent_choices_callbacks.lock().await.clone();
                                for cb in cbs {
                                    cb(session_id.clone(), turn_id.clone(), ch.clone()).await;
                                }
                            }
                            let cbs = self.agent_message_completed_callbacks.lock().await.clone();
                            for cb in cbs {
                                cb(session_id.clone(), turn_id.clone(), Some(clean.clone())).await;
                            }
                        }
                    } else if let Some(id) = msg_id {
                        let mut turns = self.active_turns.lock().await;
                        if let Some(t) = turns.get_mut(&session_id) {
                            t.seen_message_ids.insert(id);
                        }
                    }
                }
            }
            "permission.asked" | "permission.updated" => {
                let this = Arc::clone(self);
                let backend_ref = Arc::clone(backend);
                let payload = props.clone();
                tokio::spawn(async move {
                    this.handle_permission_event(payload, backend_ref).await;
                });
            }
            "form.asked" | "question.asked" => {
                let this = Arc::clone(self);
                let backend_ref = Arc::clone(backend);
                let payload = props.clone();
                tokio::spawn(async move {
                    this.handle_form_event(payload, backend_ref).await;
                });
            }
            _ => {}
        }
    }

    async fn handle_text_delta(&self, session_id: &str, turn_id: Option<String>, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let (visible, newly_parsed_choices) = {
            let mut turns = self.active_turns.lock().await;
            let turn = turns
                .entry(session_id.to_string())
                .or_insert_with(|| ActiveSessionTurn::new(turn_id.clone()));
            if let Some(ref tid) = turn_id {
                turn.seen_message_ids.insert(tid.clone());
            }
            turn.completed_message_ids.remove("__anonymous__");
            let vis = turn.choice_filter.push(delta);
            if !vis.is_empty() {
                turn.visible_text.push_str(&vis);
                turn.has_unflushed_text = true;
            }
            let ch = if !turn.choices_emitted {
                if let Some(found) = turn.choice_filter.choices() {
                    turn.choices_emitted = true;
                    Some(found)
                } else {
                    None
                }
            } else {
                None
            };
            (vis, ch)
        };

        if !visible.is_empty() {
            let cbs = self.delta_callbacks.lock().await.clone();
            for cb in cbs {
                cb(session_id.to_string(), turn_id.clone(), visible.clone()).await;
            }
        }
        if let Some(choices) = newly_parsed_choices {
            let cbs = self.agent_choices_callbacks.lock().await.clone();
            for cb in cbs {
                cb(session_id.to_string(), turn_id.clone(), choices.clone()).await;
            }
        }
    }

    async fn handle_tool_part(
        &self,
        session_id: &str,
        turn_id: Option<String>,
        part_id: &str,
        part: &Value,
    ) {
        let state_obj = part.get("state").unwrap_or(part);
        let status = state_obj
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("running");
        let tool_name = part
            .get("tool")
            .or_else(|| part.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("tool");
        let call_id = part
            .get("callID")
            .or_else(|| part.get("callId"))
            .or_else(|| part.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or(part_id);
        let input_val = state_obj.get("input").or_else(|| part.get("arguments"));
        let normalized_item = normalize_tool_part_to_item(call_id, tool_name, status, input_val);

        let is_shell = matches!(tool_name, "bash" | "shell" | "command" | "commandExecution");
        if matches!(status, "pending" | "running") {
            let is_new = {
                let mut turns = self.active_turns.lock().await;
                let turn = turns
                    .entry(session_id.to_string())
                    .or_insert_with(|| ActiveSessionTurn::new(turn_id.clone()));
                turn.started_tools.insert(call_id.to_string())
            };
            if is_new {
                let cbs = self.item_started_callbacks.lock().await.clone();
                for cb in cbs {
                    cb(
                        session_id.to_string(),
                        turn_id.clone(),
                        normalized_item.clone(),
                    )
                    .await;
                }

                // Schedule tool progress feedback timer if the tool runs longer than threshold.
                let call_key = format!("{session_id}:{call_id}");
                let mut timers = self.tool_timers.lock().await;
                if let std::collections::hash_map::Entry::Vacant(entry) = timers.entry(call_key) {
                    let delay = Duration::from_secs_f64(
                        self.config.tool_progress_feedback_sec.max(0.01),
                    );
                    let callbacks = Arc::clone(&self.tool_progress_callbacks);
                    let timers_ref = Arc::clone(&self.tool_timers);
                    let key_clone = entry.key().clone();
                    let sid = session_id.to_string();
                    let tid = turn_id.clone();
                    let label = format!("Выполняю {tool_name}");
                    let handle = tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        let cbs = callbacks.lock().await.clone();
                        for cb in cbs {
                            cb(sid.clone(), tid.clone(), label.clone()).await;
                        }
                        timers_ref.lock().await.remove(&key_clone);
                    });
                    entry.insert(handle);
                }
            }

            if is_shell {
                if let Some(out) = state_obj
                    .pointer("/metadata/output")
                    .or_else(|| state_obj.get("output"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    let cbs = self.command_output_delta_callbacks.lock().await.clone();
                    for cb in cbs {
                        cb(session_id.to_string(), turn_id.clone(), out.to_string()).await;
                    }
                }
            }
        } else if matches!(status, "completed" | "error" | "failed") {
            let call_key = format!("{session_id}:{call_id}");
            if let Some(h) = self.tool_timers.lock().await.remove(&call_key) {
                h.abort();
            }
            let first_complete = {
                let mut turns = self.active_turns.lock().await;
                let turn = turns
                    .entry(session_id.to_string())
                    .or_insert_with(|| ActiveSessionTurn::new(turn_id.clone()));
                turn.completed_tools.insert(call_id.to_string())
            };
            if first_complete {
                let (name, summary) = extract_tool_call_summary(&normalized_item)
                    .unwrap_or_else(|| (tool_name.to_string(), status.to_string()));
                let cbs = self.tool_completed_callbacks.lock().await.clone();
                for cb in cbs {
                    cb(
                        session_id.to_string(),
                        turn_id.clone(),
                        name.clone(),
                        summary.clone(),
                    )
                    .await;
                }
            }
        }
    }

    async fn finalize_turn(&self, session_id: &str, turn_id: Option<String>, params: Value) {
        self.cancel_tool_timers_for_session(session_id).await;
        let finished_turn = self.active_turns.lock().await.remove(session_id);
        let (
            final_turn_id,
            trailing,
            choices_opt,
            full_visible,
            should_emit_completed,
            ids_to_remember,
        ) = match finished_turn {
            Some(mut t) => {
                let already_emitted_completed =
                    !t.completed_message_ids.is_empty() && !t.has_unflushed_text;
                let tail = t.choice_filter.finish();
                if !tail.is_empty() {
                    t.visible_text.push_str(&tail);
                    if !already_emitted_completed {
                        t.has_unflushed_text = true;
                    }
                }
                let ch = if !t.choices_emitted {
                    t.choice_filter.choices()
                } else {
                    None
                };
                let mut remembered = t.seen_message_ids;
                for id in t.completed_message_ids {
                    if id != "__anonymous__" {
                        remembered.insert(id);
                    }
                }
                let final_tid = turn_id.or(t.turn_id);
                if let Some(ref tid) = final_tid {
                    remembered.insert(tid.clone());
                }
                (
                    final_tid,
                    tail,
                    ch,
                    t.visible_text,
                    t.has_unflushed_text,
                    remembered,
                )
            }
            None => {
                let mut remembered = HashSet::new();
                if let Some(ref tid) = turn_id {
                    remembered.insert(tid.clone());
                }
                (
                    turn_id,
                    String::new(),
                    None,
                    String::new(),
                    false,
                    remembered,
                )
            }
        };

        if !ids_to_remember.is_empty() {
            self.known_assistant_ids
                .lock()
                .await
                .entry(session_id.to_string())
                .or_default()
                .extend(ids_to_remember);
        }

        if !trailing.is_empty() {
            let cbs = self.delta_callbacks.lock().await.clone();
            for cb in cbs {
                cb(
                    session_id.to_string(),
                    final_turn_id.clone(),
                    trailing.clone(),
                )
                .await;
            }
        }
        if let Some(choices) = choices_opt {
            let cbs = self.agent_choices_callbacks.lock().await.clone();
            for cb in cbs {
                cb(
                    session_id.to_string(),
                    final_turn_id.clone(),
                    choices.clone(),
                )
                .await;
            }
        }
        if should_emit_completed && !full_visible.is_empty() {
            let cbs = self.agent_message_completed_callbacks.lock().await.clone();
            for cb in cbs {
                cb(
                    session_id.to_string(),
                    final_turn_id.clone(),
                    Some(full_visible.clone()),
                )
                .await;
            }
        }

        if let Some(tx) = self.turn_waiters.lock().await.remove(session_id) {
            if let Some(err) = params.get("error").filter(|v| !v.is_null()) {
                let err_str = err
                    .as_str()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| err.to_string());
                let _ = tx.send(Err(err_str));
            } else {
                let _ = tx.send(Ok(full_visible));
            }
        }

        let cbs = self.turn_completed_callbacks.lock().await.clone();
        for cb in cbs {
            cb(session_id.to_string(), final_turn_id.clone(), params.clone()).await;
        }
    }

    async fn handle_permission_event(
        self: Arc<Self>,
        params: Value,
        backend: Arc<dyn OpenCodeBackend>,
    ) {
        let request_id = params
            .get("id")
            .or_else(|| params.get("requestID"))
            .or_else(|| params.get("permissionID"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if request_id.is_empty() {
            return;
        }
        let session_id = extract_event_session_id(&params).unwrap_or_default();
        let turn_id = params
            .get("messageID")
            .or_else(|| params.get("turnId"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string);

        if self.config.permission_mode == "allow" {
            let decision = ApprovalDecision {
                approved: true,
                reason: "permission_mode=allow".to_string(),
            };
            if let Err(err) = backend
                .reply_permission(&session_id, &request_id, &decision)
                .await
            {
                warn!(request_id = %request_id, "Failed to auto-approve OpenCode permission: {err}");
            }
            return;
        }

        let command = params
            .get("title")
            .or_else(|| params.get("command"))
            .or_else(|| params.get("permission"))
            .or_else(|| params.get("action"))
            .or_else(|| params.get("pattern"))
            .and_then(|v| v.as_str())
            .unwrap_or("выполнить действие")
            .to_string();
        let reason = params
            .get("reason")
            .or_else(|| params.get("description"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let req = OpenCodeApprovalRequest {
            request_id: request_id.clone(),
            session_id: session_id.clone(),
            turn_id,
            command,
            reason,
            raw_params: params,
        };

        let handler_cfg = {
            let guard = self.approval_handler.lock().await;
            guard
                .as_ref()
                .map(|c| (Arc::clone(&c.callback), c.inner_timeout_sec))
        };

        let decision = match handler_cfg {
            Some((cb, inner_timeout)) => {
                let mut outer = self.config.approval_timeout_sec;
                if let Some(inner) = inner_timeout {
                    let margin = inner.clamp(0.15, 15.0);
                    outer = outer.max(inner + margin);
                }
                match tokio::time::timeout(Duration::from_secs_f64(outer.max(0.05)), cb(req)).await
                {
                    Ok(dec) => dec,
                    Err(_) => ApprovalDecision {
                        approved: false,
                        reason: "timeout".to_string(),
                    },
                }
            }
            None => ApprovalDecision {
                approved: false,
                reason: "no_handler".to_string(),
            },
        };

        if let Err(err) = backend
            .reply_permission(&session_id, &request_id, &decision)
            .await
        {
            warn!(request_id = %request_id, "Failed to reply to OpenCode permission: {err}");
        }
    }

    async fn handle_form_event(
        self: Arc<Self>,
        params: Value,
        backend: Arc<dyn OpenCodeBackend>,
    ) {
        let request_id = params
            .get("id")
            .or_else(|| params.get("requestID"))
            .or_else(|| params.get("formID"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if request_id.is_empty() {
            return;
        }
        let session_id = extract_event_session_id(&params).unwrap_or_default();
        let turn_id = params
            .get("messageID")
            .or_else(|| params.get("turnId"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        let questions = parse_user_input_questions(&params);
        let handler = self.user_input_handler.lock().await.clone();

        let answers = if let (Some(cb), false) = (handler, questions.is_empty()) {
            let req = OpenCodeUserInputRequest {
                request_id: request_id.clone(),
                session_id: session_id.clone(),
                turn_id,
                questions,
                raw_params: params,
            };
            let timeout_sec = self.config.approval_timeout_sec.max(180.0);
            match tokio::time::timeout(Duration::from_secs_f64(timeout_sec), cb(req)).await {
                Ok(ans) => ans,
                Err(_) => {
                    warn!(request_id = %request_id, "Timed out waiting for OpenCode form/user input");
                    HashMap::new()
                }
            }
        } else {
            HashMap::new()
        };

        if let Err(err) = backend.reply_form(&session_id, &request_id, &answers).await {
            warn!(request_id = %request_id, "Failed to reply to OpenCode form: {err}");
        }
    }
}

pub fn extract_choices_from_text(text: &str) -> (String, Option<TranscriptChoices>) {
    let mut filter = ChoiceBlockFilter::new();
    let mut out = filter.push(text);
    out.push_str(&filter.finish());
    (out.trim().to_string(), filter.choices())
}

fn extract_session_id(val: &Value) -> Option<String> {
    val.get("id")
        .or_else(|| val.get("sessionID"))
        .or_else(|| val.get("sessionId"))
        .or_else(|| val.pointer("/session/id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn extract_event_session_id(val: &Value) -> Option<String> {
    val.get("sessionID")
        .or_else(|| val.get("sessionId"))
        .or_else(|| val.pointer("/part/sessionID"))
        .or_else(|| val.pointer("/info/sessionID"))
        .or_else(|| val.pointer("/session/id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn message_role(msg: &Value) -> &str {
    msg.pointer("/info/role")
        .or_else(|| msg.get("role"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
}

fn message_id(msg: &Value) -> Option<String> {
    msg.pointer("/info/id")
        .or_else(|| msg.get("id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn extract_message_text(msg: &Value) -> String {
    if let Some(parts) = msg.get("parts").and_then(|v| v.as_array()) {
        let mut out = String::new();
        for p in parts {
            if p.get("type").and_then(|v| v.as_str()) == Some("text") {
                if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                    out.push_str(t);
                }
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    msg.get("text")
        .or_else(|| msg.pointer("/info/text"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn normalize_tool_part_to_item(
    call_id: &str,
    tool_name: &str,
    status: &str,
    input: Option<&Value>,
) -> Value {
    let lower = tool_name.to_ascii_lowercase();
    if matches!(lower.as_str(), "bash" | "shell" | "command" | "commandexecution") {
        let cmd = input
            .and_then(|v| {
                v.get("command")
                    .or_else(|| v.get("cmd"))
                    .and_then(|c| c.as_str())
            })
            .unwrap_or("");
        return json!({
            "id": call_id,
            "type": "commandExecution",
            "command": cmd,
            "status": status,
        });
    }
    if lower.contains("websearch") || lower.contains("web_search") || lower == "webfetch" {
        let query = input
            .and_then(|v| v.get("query").or_else(|| v.get("q")).and_then(|s| s.as_str()))
            .unwrap_or("");
        let url = input
            .and_then(|v| v.get("url").and_then(|s| s.as_str()))
            .unwrap_or("");
        return json!({
            "id": call_id,
            "type": "webSearch",
            "query": query,
            "url": url,
            "status": status,
        });
    }
    json!({
        "id": call_id,
        "type": "mcpToolCall",
        "tool": tool_name,
        "arguments": input.cloned().unwrap_or(Value::Null),
        "status": status,
    })
}

pub fn parse_user_input_questions(params: &Value) -> Vec<UserInputQuestion> {
    let Some(arr) = params
        .get("questions")
        .or_else(|| params.get("fields"))
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (idx, item) in arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let id = obj
            .get("id")
            .or_else(|| obj.get("name"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("q{}", idx + 1));
        let header = obj
            .get("header")
            .or_else(|| obj.get("title"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let question = obj
            .get("question")
            .or_else(|| obj.get("label"))
            .or_else(|| obj.get("prompt"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if question.is_empty() {
            continue;
        }
        let allow_custom = obj
            .get("isOther")
            .or_else(|| obj.get("allowCustom"))
            .or_else(|| obj.get("allow_custom"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let is_secret = obj
            .get("isSecret")
            .or_else(|| obj.get("is_secret"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let mut options = Vec::new();
        if let Some(opts) = obj.get("options").and_then(|v| v.as_array()) {
            for opt in opts {
                if let Some(s) = opt.as_str() {
                    let lbl = s.trim();
                    if !lbl.is_empty() {
                        options.push(ChoiceOption {
                            label: lbl.to_string(),
                            description: None,
                        });
                    }
                } else if let Some(o) = opt.as_object() {
                    let lbl = o
                        .get("label")
                        .or_else(|| o.get("title"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .unwrap_or("");
                    if !lbl.is_empty() {
                        let desc = o
                            .get("description")
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty());
                        options.push(ChoiceOption {
                            label: lbl.to_string(),
                            description: desc,
                        });
                    }
                }
            }
        }
        out.push(UserInputQuestion {
            id,
            header,
            question,
            options,
            allow_custom,
            is_secret,
        });
    }
    out
}

fn parse_u64_any(obj: &Value, keys: &[&str]) -> u64 {
    for key in keys {
        if let Some(v) = obj.get(*key) {
            if let Some(n) = v.as_u64().or_else(|| v.as_i64().and_then(|x| u64::try_from(x).ok())) {
                return n;
            }
        }
    }
    0
}

pub fn parse_session_token_usage(info: &Value) -> Option<ThreadTokenUsage> {
    let tokens = info
        .get("tokens")
        .or_else(|| info.get("usage"))
        .or_else(|| info.get("tokenUsage"))?;
    let input = parse_u64_any(tokens, &["input", "inputTokens", "prompt_tokens"]);
    let output = parse_u64_any(tokens, &["output", "outputTokens", "completion_tokens"]);
    let cached = tokens
        .pointer("/cache/read")
        .and_then(|v| v.as_u64())
        .unwrap_or_else(|| parse_u64_any(tokens, &["cachedInputTokens", "cached_tokens"]));
    let total = parse_u64_any(tokens, &["total", "totalTokens", "total_tokens"]);
    let total_eff = if total > 0 { total } else { input + output };
    if input == 0 && output == 0 && total_eff == 0 {
        return None;
    }
    let model_context_window = info
        .get("modelContextWindow")
        .or_else(|| tokens.get("contextWindow"))
        .and_then(|v| v.as_u64());
    Some(ThreadTokenUsage {
        last_input_tokens: if input > 0 { input } else { total_eff },
        last_cached_input_tokens: cached,
        last_output_tokens: output,
        last_total_tokens: total_eff,
        total_input_tokens: input,
        total_output_tokens: output,
        model_context_window,
    })
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.chars().count() <= max_chars {
        single
    } else {
        let mut out: String = single.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

pub fn extract_reasoning_summary(item: &Value) -> Option<String> {
    if let Some(summary) = item.get("summary") {
        if let Some(arr) = summary.as_array() {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(|v| {
                    v.as_str()
                        .map(str::trim)
                        .or_else(|| v.get("text").and_then(|t| t.as_str()).map(str::trim))
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                })
                .collect();
            if !parts.is_empty() {
                return Some(parts.join("\n"));
            }
        } else if let Some(s) = summary.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(s.to_string());
        }
    }
    item.get("text")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn extract_web_search_label_and_detail(item: &Value) -> (String, Option<String>) {
    let action_type = item
        .pointer("/action/type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let query = item
        .get("query")
        .and_then(|v| v.as_str())
        .or_else(|| item.pointer("/action/query").and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 100));
    let url = item
        .pointer("/action/url")
        .and_then(|v| v.as_str())
        .or_else(|| item.get("url").and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 100));

    if (action_type.contains("open") || url.is_some()) && query.is_none() {
        ("Открывает сайт".to_string(), url)
    } else {
        (
            "Поиск в сети".to_string(),
            query.map(|q| format!("«{q}»")).or(url),
        )
    }
}

pub fn extract_tool_call_summary(item: &Value) -> Option<(String, String)> {
    let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match item_type {
        "mcpToolCall" | "mcp_tool_call" | "tool" => {
            let tool = item
                .get("tool")
                .or_else(|| item.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("mcp_tool");
            let server = item.get("server").and_then(|v| v.as_str()).unwrap_or("");
            let full_name = if server.is_empty() || tool.starts_with(server) {
                tool.to_string()
            } else {
                format!("{server}/{tool}")
            };
            let status = item
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("completed");
            let status_norm = if status == "error" { "failed" } else { status };
            let args_brief = item
                .get("arguments")
                .filter(|v| !v.is_null())
                .map(|v| match v {
                    Value::String(s) => truncate_chars(s, 100),
                    other => truncate_chars(&other.to_string(), 100),
                })
                .filter(|s| !s.is_empty() && s != "{}");
            let summary = match args_brief {
                Some(args) => format!("{status_norm} ({args})"),
                None => status_norm.to_string(),
            };
            Some((full_name, summary))
        }
        "commandExecution" | "command_execution" => {
            let cmd = match item.get("command") {
                Some(Value::String(s)) => truncate_chars(s, 100),
                Some(Value::Array(arr)) => {
                    let joined = arr
                        .iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join(" ");
                    truncate_chars(&joined, 100)
                }
                _ => String::new(),
            };
            let status = item
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("completed");
            let status_norm = if status == "error" { "failed" } else { status };
            let summary = if cmd.is_empty() {
                status_norm.to_string()
            } else {
                format!("{status_norm}: `{cmd}`")
            };
            Some(("shell".to_string(), summary))
        }
        "webSearch" | "web_search" | "web_search_call" => {
            let (label, detail) = extract_web_search_label_and_detail(item);
            let status = item.get("status").and_then(|v| v.as_str()).unwrap_or("");
            let summary = match detail {
                Some(d) if matches!(status, "failed" | "error") => format!("failed: {label}: {d}"),
                Some(d) => format!("{label}: {d}"),
                None if !status.is_empty() => format!("{label}: {status}"),
                None => label.clone(),
            };
            Some(("web_search".to_string(), summary))
        }
        _ => None,
    }
}

pub fn describe_started_item(item: &Value) -> Option<StartedItemInfo> {
    let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let item_id = item
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    match item_type {
        "reasoning" => Some(StartedItemInfo {
            item_id,
            kind: ThinkingStepKind::Reasoning,
            label: "Обдумывание".to_string(),
            detail: None,
        }),
        "mcpToolCall" | "mcp_tool_call" | "tool" => {
            let tool = item
                .get("tool")
                .or_else(|| item.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("mcp_tool");
            let server = item.get("server").and_then(|v| v.as_str()).unwrap_or("");
            let label = if server.is_empty() || tool.starts_with(server) {
                tool.to_string()
            } else {
                format!("{server}/{tool}")
            };
            let detail = item
                .get("arguments")
                .filter(|v| !v.is_null())
                .map(|v| match v {
                    Value::String(s) => truncate_chars(s, 100),
                    other => truncate_chars(&other.to_string(), 100),
                })
                .filter(|s| !s.is_empty() && s != "{}");
            Some(StartedItemInfo {
                item_id,
                kind: ThinkingStepKind::Tool,
                label,
                detail,
            })
        }
        "commandExecution" | "command_execution" => {
            let cmd = match item.get("command") {
                Some(Value::String(s)) => truncate_chars(s, 100),
                Some(Value::Array(arr)) => {
                    let joined = arr
                        .iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join(" ");
                    truncate_chars(&joined, 100)
                }
                _ => String::new(),
            };
            Some(StartedItemInfo {
                item_id,
                kind: ThinkingStepKind::Command,
                label: "shell".to_string(),
                detail: if cmd.is_empty() { None } else { Some(cmd) },
            })
        }
        "fileChange" | "file_change" => Some(StartedItemInfo {
            item_id,
            kind: ThinkingStepKind::Tool,
            label: "file_change".to_string(),
            detail: None,
        }),
        "webSearch" | "web_search" | "web_search_call" => {
            let (label, detail) = extract_web_search_label_and_detail(item);
            Some(StartedItemInfo {
                item_id,
                kind: ThinkingStepKind::Tool,
                label,
                detail,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parser_handles_chunked_multiline_and_comments() {
        let mut parser = SseFrameParser::default();
        let part1 = b": keepalive\r\nevent: message.part.updated\r\nid: 42\r\ndata: {\"type\":\"message.part";
        let part2 = b".updated\",\ndata: \"properties\":{\"text\":\"ok\"}}\n\n";
        assert!(parser.push_bytes(part1).is_empty());
        let events = parser.push_bytes(part2);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("message.part.updated"));
        assert_eq!(events[0].id.as_deref(), Some("42"));
        assert_eq!(events[0].data["properties"]["text"], "ok");
    }

    #[tokio::test]
    async fn client_dispatches_sse_choices_tools_permissions_and_reconnect_sync() {
        let mock = InMemoryMockOpenCodeBackend::new(false);
        let cfg = OpenCodeConfig {
            permission_mode: "ask".to_string(),
            ..OpenCodeConfig::default()
        };
        let store = StateStore::new(false);
        let client = OpenCodeClient::new(
            cfg,
            Some(store.clone()),
            Some(Arc::clone(&mock) as Arc<dyn OpenCodeBackend>),
        );

        let deltas = Arc::new(Mutex::new(Vec::<String>::new()));
        let choices_seen = Arc::new(Mutex::new(Vec::<TranscriptChoices>::new()));
        let completed = Arc::new(Mutex::new(Vec::<String>::new()));
        let tools_done = Arc::new(Mutex::new(Vec::<(String, String)>::new()));

        let d = Arc::clone(&deltas);
        client
            .on_agent_delta(Arc::new(move |_sid, _tid, delta| {
                let d = Arc::clone(&d);
                Box::pin(async move {
                    d.lock().await.push(delta);
                })
            }))
            .await;

        let ch = Arc::clone(&choices_seen);
        client
            .on_agent_choices(Arc::new(move |_sid, _tid, choices| {
                let ch = Arc::clone(&ch);
                Box::pin(async move {
                    ch.lock().await.push(choices);
                })
            }))
            .await;

        let c = Arc::clone(&completed);
        client
            .on_turn_completed(Arc::new(move |sid, _tid, _params| {
                let c = Arc::clone(&c);
                Box::pin(async move {
                    c.lock().await.push(sid);
                })
            }))
            .await;

        let td = Arc::clone(&tools_done);
        client
            .on_tool_completed(Arc::new(move |_sid, _tid, name, summary| {
                let td = Arc::clone(&td);
                Box::pin(async move {
                    td.lock().await.push((name, summary));
                })
            }))
            .await;

        client
            .set_approval_handler(
                Arc::new(|_req| {
                    Box::pin(async move {
                        ApprovalDecision {
                            approved: true,
                            reason: "user_ok".to_string(),
                        }
                    })
                }),
                Some(5.0),
            )
            .await;

        assert!(client.start().await.unwrap());
        let sid = client.create_session("System", None, Some("Voice")).await.unwrap();
        let _tid = client
            .send_prompt(&sid, "Включи музыку", PromptOptions::default())
            .await
            .unwrap();

        // Tool start + complete, permission request, text + [[CHOICES:...]], then session.idle.
        mock.emit_event(OpenCodeSseEvent {
            event: Some("message.part.updated".to_string()),
            id: None,
            data: json!({
                "type": "message.part.updated",
                "properties": {
                    "sessionID": sid,
                    "part": {
                        "id": "p-tool",
                        "callID": "call-1",
                        "type": "tool",
                        "tool": "engram-media_play",
                        "state": { "status": "running", "input": { "query": "jazz" } }
                    }
                }
            }),
        })
        .await;
        mock.emit_event(OpenCodeSseEvent {
            event: Some("permission.asked".to_string()),
            id: None,
            data: json!({
                "type": "permission.asked",
                "properties": {
                    "id": "perm-1",
                    "sessionID": sid,
                    "title": "Run shell command"
                }
            }),
        })
        .await;
        mock.emit_event(OpenCodeSseEvent {
            event: Some("message.part.updated".to_string()),
            id: None,
            data: json!({
                "type": "message.part.updated",
                "properties": {
                    "sessionID": sid,
                    "part": {
                        "id": "p-tool",
                        "callID": "call-1",
                        "type": "tool",
                        "tool": "engram-media_play",
                        "state": { "status": "completed" }
                    }
                }
            }),
        })
        .await;
        mock.emit_event(OpenCodeSseEvent {
            event: Some("message.part.updated".to_string()),
            id: None,
            data: json!({
                "type": "message.part.updated",
                "properties": {
                    "sessionID": sid,
                    "delta": "Что включить? [[CHOICES:{\"question\":\"Жанр\",\"options\":[\"Джаз\",\"Рок\"]}]]",
                    "part": { "id": "p-txt", "type": "text" }
                }
            }),
        })
        .await;
        mock.emit_event(OpenCodeSseEvent {
            event: Some("session.idle".to_string()),
            id: None,
            data: json!({ "type": "session.idle", "properties": { "sessionID": sid } }),
        })
        .await;

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(deltas.lock().await.concat().trim(), "Что включить?");
        assert_eq!(choices_seen.lock().await.len(), 1);
        assert_eq!(choices_seen.lock().await[0].options.len(), 2);
        assert_eq!(tools_done.lock().await.len(), 1);
        assert_eq!(completed.lock().await.len(), 1);
        assert_eq!(mock.recorded_permission_replies().await.len(), 1);
        assert!(mock.recorded_permission_replies().await[0].2.approved);

        // Verify mid-turn SSE drop recovery via list_messages sync.
        let _tid2 = client
            .send_prompt(&sid, "Проверь погоду", PromptOptions::default())
            .await
            .unwrap();
        mock.set_session_messages(
            &sid,
            vec![json!({
                "info": { "id": "m-recovered", "role": "assistant", "time": { "completed": 12345 } },
                "parts": [{ "type": "text", "text": "В Москве солнечно." }]
            })],
        )
        .await;
        mock.emit_reconnected().await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(completed.lock().await.len(), 2);
        assert!(deltas.lock().await.concat().contains("В Москве солнечно."));

        client.stop().await;
    }

    #[tokio::test]
    async fn reconnect_sync_ignores_previous_turn_completed_message_and_waits_for_new_reply() {
        let mock = InMemoryMockOpenCodeBackend::new(false);
        let client = OpenCodeClient::new(
            OpenCodeConfig::default(),
            None,
            Some(Arc::clone(&mock) as Arc<dyn OpenCodeBackend>),
        );

        let completed_messages = Arc::new(Mutex::new(Vec::<String>::new()));
        let completed_turns = Arc::new(Mutex::new(Vec::<Option<String>>::new()));

        let cm = Arc::clone(&completed_messages);
        client
            .on_agent_message_completed(Arc::new(move |_sid, _tid, text| {
                let cm = Arc::clone(&cm);
                Box::pin(async move {
                    if let Some(t) = text {
                        cm.lock().await.push(t);
                    }
                })
            }))
            .await;

        let ct = Arc::clone(&completed_turns);
        client
            .on_turn_completed(Arc::new(move |_sid, tid, _params| {
                let ct = Arc::clone(&ct);
                Box::pin(async move {
                    ct.lock().await.push(tid);
                })
            }))
            .await;

        assert!(client.start().await.unwrap());
        let sid = client.create_session("System", None, Some("Voice")).await.unwrap();

        // Turn 1 completes and leaves m1 in backend history.
        let _t1 = client
            .send_prompt(&sid, "Первый вопрос", PromptOptions::default())
            .await
            .unwrap();
        let u1 = json!({
            "info": { "id": "u1", "role": "user" },
            "parts": [{ "type": "text", "text": "Первый вопрос" }]
        });
        let m1 = json!({
            "info": { "id": "m1", "role": "assistant", "time": { "completed": 1001 } },
            "parts": [{ "type": "text", "text": "Первый ответ" }]
        });
        mock.set_session_messages(&sid, vec![u1.clone(), m1.clone()])
            .await;
        mock.emit_event(OpenCodeSseEvent {
            event: Some("message.updated".to_string()),
            id: None,
            data: json!({
                "type": "message.updated",
                "properties": {
                    "sessionID": sid,
                    "info": { "id": "m1", "role": "assistant", "time": { "completed": 1001 } },
                    "parts": [{ "type": "text", "text": "Первый ответ" }]
                }
            }),
        })
        .await;
        mock.emit_event(OpenCodeSseEvent {
            event: Some("session.idle".to_string()),
            id: None,
            data: json!({ "type": "session.idle", "properties": { "sessionID": sid } }),
        })
        .await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(completed_turns.lock().await.len(), 1);
        assert_eq!(*completed_messages.lock().await, vec!["Первый ответ"]);

        // Turn 2 starts; SSE drops & reconnects before OpenCode persists Turn 2's assistant reply.
        let _t2 = client
            .send_prompt(&sid, "Второй вопрос", PromptOptions::default())
            .await
            .unwrap();
        // Reconnect while history still only has [u1, m1].
        mock.emit_reconnected().await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(completed_turns.lock().await.len(), 1);
        assert_eq!(*completed_messages.lock().await, vec!["Первый ответ"]);

        // Reconnect again after u2 is persisted, still without m2.
        let u2 = json!({
            "info": { "id": "u2", "role": "user" },
            "parts": [{ "type": "text", "text": "Второй вопрос" }]
        });
        mock.set_session_messages(&sid, vec![u1.clone(), m1.clone(), u2.clone()])
            .await;
        mock.emit_reconnected().await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(completed_turns.lock().await.len(), 1);
        assert_eq!(*completed_messages.lock().await, vec!["Первый ответ"]);

        // Turn 2's m2 arrives and finalizes cleanly via reconnect sync.
        let m2 = json!({
            "info": { "id": "m2", "role": "assistant", "time": { "completed": 2002 } },
            "parts": [{ "type": "text", "text": "Второй ответ" }]
        });
        mock.set_session_messages(&sid, vec![u1, m1, u2, m2]).await;
        mock.emit_reconnected().await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(completed_turns.lock().await.len(), 2);
        assert_eq!(completed_turns.lock().await[1].as_deref(), Some("m2"));
        assert_eq!(
            *completed_messages.lock().await,
            vec!["Первый ответ", "Второй ответ"]
        );

        client.stop().await;
    }

    #[tokio::test]
    async fn deduplicates_agent_message_completed_on_repeated_completion_events() {
        let mock = InMemoryMockOpenCodeBackend::new(false);
        let client = OpenCodeClient::new(
            OpenCodeConfig::default(),
            None,
            Some(Arc::clone(&mock) as Arc<dyn OpenCodeBackend>),
        );

        let completed_messages = Arc::new(Mutex::new(Vec::<String>::new()));
        let token_updates = Arc::new(Mutex::new(Vec::<u64>::new()));
        let turns_done = Arc::new(Mutex::new(0usize));

        let cm = Arc::clone(&completed_messages);
        client
            .on_agent_message_completed(Arc::new(move |_sid, _tid, text| {
                let cm = Arc::clone(&cm);
                Box::pin(async move {
                    if let Some(t) = text {
                        cm.lock().await.push(t);
                    }
                })
            }))
            .await;

        let tu = Arc::clone(&token_updates);
        client
            .on_token_usage(Arc::new(move |_sid, _tid, usage| {
                let tu = Arc::clone(&tu);
                Box::pin(async move {
                    tu.lock().await.push(usage.last_total_tokens);
                })
            }))
            .await;

        let td = Arc::clone(&turns_done);
        client
            .on_turn_completed(Arc::new(move |_sid, _tid, _params| {
                let td = Arc::clone(&td);
                Box::pin(async move {
                    *td.lock().await += 1;
                })
            }))
            .await;

        assert!(client.start().await.unwrap());
        let sid = client.create_session("System", None, Some("Voice")).await.unwrap();
        let _tid = client
            .send_prompt(&sid, "Привет", PromptOptions::default())
            .await
            .unwrap();

        // First message.updated with time.completed != null.
        mock.emit_event(OpenCodeSseEvent {
            event: Some("message.updated".to_string()),
            id: None,
            data: json!({
                "type": "message.updated",
                "properties": {
                    "sessionID": sid,
                    "info": { "id": "m-dup", "role": "assistant", "time": { "completed": 100 } },
                    "parts": [{ "type": "text", "text": "Готово" }]
                }
            }),
        })
        .await;
        // Duplicate message.completed for the same message ID.
        mock.emit_event(OpenCodeSseEvent {
            event: Some("message.completed".to_string()),
            id: None,
            data: json!({
                "type": "message.completed",
                "properties": {
                    "sessionID": sid,
                    "info": { "id": "m-dup", "role": "assistant", "time": { "completed": 100 } },
                    "parts": [{ "type": "text", "text": "Готово" }]
                }
            }),
        })
        .await;
        // Follow-up message.updated attaching final token usage.
        mock.emit_event(OpenCodeSseEvent {
            event: Some("message.updated".to_string()),
            id: None,
            data: json!({
                "type": "message.updated",
                "properties": {
                    "sessionID": sid,
                    "info": {
                        "id": "m-dup",
                        "role": "assistant",
                        "time": { "completed": 100 },
                        "tokens": { "input": 10, "output": 5, "total": 15 }
                    },
                    "parts": [{ "type": "text", "text": "Готово" }]
                }
            }),
        })
        .await;
        mock.emit_event(OpenCodeSseEvent {
            event: Some("session.idle".to_string()),
            id: None,
            data: json!({ "type": "session.idle", "properties": { "sessionID": sid } }),
        })
        .await;

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(*completed_messages.lock().await, vec!["Готово"]);
        assert_eq!(*token_updates.lock().await, vec![15]);
        assert_eq!(*turns_done.lock().await, 1);

        client.stop().await;
    }

    #[tokio::test]
    async fn flushes_trailing_choice_prefix_without_double_agent_message_completed() {
        let mock = InMemoryMockOpenCodeBackend::new(false);
        let client = OpenCodeClient::new(
            OpenCodeConfig::default(),
            None,
            Some(Arc::clone(&mock) as Arc<dyn OpenCodeBackend>),
        );

        let deltas = Arc::new(Mutex::new(Vec::<String>::new()));
        let completed_messages = Arc::new(Mutex::new(Vec::<String>::new()));
        let turns_done = Arc::new(Mutex::new(0usize));

        let d = Arc::clone(&deltas);
        client
            .on_agent_delta(Arc::new(move |_sid, _tid, delta| {
                let d = Arc::clone(&d);
                Box::pin(async move {
                    d.lock().await.push(delta);
                })
            }))
            .await;

        let cm = Arc::clone(&completed_messages);
        client
            .on_agent_message_completed(Arc::new(move |_sid, _tid, text| {
                let cm = Arc::clone(&cm);
                Box::pin(async move {
                    if let Some(t) = text {
                        cm.lock().await.push(t);
                    }
                })
            }))
            .await;

        let td = Arc::clone(&turns_done);
        client
            .on_turn_completed(Arc::new(move |_sid, _tid, _params| {
                let td = Arc::clone(&td);
                Box::pin(async move {
                    *td.lock().await += 1;
                })
            }))
            .await;

        assert!(client.start().await.unwrap());
        let sid = client.create_session("System", None, Some("Voice")).await.unwrap();
        let _tid = client
            .send_prompt(&sid, "Тест", PromptOptions::default())
            .await
            .unwrap();

        // Streamed deltas ending with an incomplete ChoiceBlockFilter prefix ("[")
        mock.emit_event(OpenCodeSseEvent {
            event: Some("message.part.updated".to_string()),
            id: None,
            data: json!({
                "type": "message.part.updated",
                "properties": {
                    "sessionID": sid,
                    "messageID": "m-bracket",
                    "delta": "Ответ [",
                    "part": { "id": "p-1", "type": "text" }
                }
            }),
        })
        .await;
        // Message completes, then session goes idle.
        mock.emit_event(OpenCodeSseEvent {
            event: Some("message.updated".to_string()),
            id: None,
            data: json!({
                "type": "message.updated",
                "properties": {
                    "sessionID": sid,
                    "info": { "id": "m-bracket", "role": "assistant", "time": { "completed": 200 } },
                    "parts": [{ "type": "text", "text": "Ответ [" }]
                }
            }),
        })
        .await;
        mock.emit_event(OpenCodeSseEvent {
            event: Some("session.idle".to_string()),
            id: None,
            data: json!({ "type": "session.idle", "properties": { "sessionID": sid } }),
        })
        .await;

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(deltas.lock().await.concat(), "Ответ [");
        assert_eq!(*completed_messages.lock().await, vec!["Ответ ["]);
        assert_eq!(*turns_done.lock().await, 1);

        client.stop().await;
    }
}
