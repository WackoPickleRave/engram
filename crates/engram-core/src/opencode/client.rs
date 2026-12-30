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
pub type ToolCallEventCallback =
    Arc<dyn Fn(String, Option<String>, ToolCallEvent) -> BoxFuture<()> + Send + Sync>;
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
    pub command: Option<String>,
}

/// Structured tool-call telemetry emitted on start and completion for durable persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallEvent {
    pub call_id: String,
    pub name: String,
    pub kind: String, // "tool" | "command" | "web_search"
    pub args_json: Option<String>,
    pub result_preview: Option<String>,
    pub command: Option<String>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub status: String, // "running" | "completed" | "failed"
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub duration_ms: Option<i64>,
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
pub const AGENT_VOICE: &str = "engram_voice";
pub const AGENT_WORKER: &str = "engram_worker";
pub const AGENT_CONSOLIDATOR: &str = "engram_consolidator";

fn expected_model_for_agent(cfg: &OpenCodeConfig, agent: &str) -> Option<String> {
    match agent {
        AGENT_VOICE => {
            let eff = cfg.resolved_front_effort();
            Some(format!("{}#{eff}", cfg.full_front_model_id()))
        }
        AGENT_WORKER => {
            let eff = cfg.resolved_brain_effort();
            Some(format!("{}#{eff}", cfg.full_brain_model_id()))
        }
        AGENT_CONSOLIDATOR => Some(cfg.full_notools_model_id()),
        _ => None,
    }
}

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
        agent: Option<&str>,
    ) -> Result<String>;
    async fn switch_agent(&self, _session_id: &str, _agent: &str) -> Result<()> {
        Ok(())
    }
    async fn set_instructions(&self, _session_id: &str, _instructions: &str) -> Result<()> {
        Ok(())
    }
    async fn set_model(&self, _session_id: &str, _model_spec: &str) -> Result<()> {
        Ok(())
    }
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
    session_models: Mutex<HashMap<String, String>>,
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
            session_models: Mutex::new(HashMap::new()),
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
        let data = unwrap_data(&raw);
        Ok(OpenCodeServerInfo {
            version: data
                .get("version")
                .and_then(|v| v.as_str())
                .map(ToString::to_string),
            directory: data
                .get("directory")
                .or_else(|| data.get("cwd"))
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
        agent: Option<&str>,
    ) -> Result<String> {
        let url = format!("{}/api/session", self.base_url());
        let mut body = serde_json::Map::new();
        if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
            body.insert("title".to_string(), Value::String(t.to_string()));
        }
        if let Some(dir) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
            body.insert("location".to_string(), json!({ "directory": dir }));
        }
        if let Some(ag) = agent.map(str::trim).filter(|s| !s.is_empty()) {
            body.insert("agent".to_string(), Value::String(ag.to_string()));
        }
        let resp = self
            .apply_auth(self.http.post(&url))
            .json(&Value::Object(body))
            .send()
            .await?;
        let raw = Self::parse_json_response(resp).await?;
        let session_id = extract_session_id(&raw)
            .ok_or_else(|| anyhow!("Unexpected /api/session response: {raw}"))?;

        if let Some(expected) = agent
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|ag| expected_model_for_agent(&self.config, ag))
        {
            self.session_models
                .lock()
                .await
                .insert(session_id.clone(), expected);
        }
        if let Some(sys) = system.map(str::trim).filter(|s| !s.is_empty()) {
            let _ = self.set_instructions(&session_id, sys).await;
        }
        Ok(session_id)
    }

    async fn switch_agent(&self, session_id: &str, agent: &str) -> Result<()> {
        let ag = agent.trim();
        if ag.is_empty() {
            return Ok(());
        }
        let url = format!("{}/api/session/{session_id}/agent", self.base_url());
        let resp = self
            .apply_auth(self.http.post(&url))
            .json(&json!({ "agent": ag }))
            .send()
            .await?;
        let _ = Self::parse_json_response(resp).await?;
        Ok(())
    }

    async fn set_instructions(&self, session_id: &str, instructions: &str) -> Result<()> {
        let sys = instructions.trim();
        if sys.is_empty() {
            return Ok(());
        }
        let inst_url = format!(
            "{}/api/experimental/session/{session_id}/instructions/entries/engram_system",
            self.base_url()
        );
        match self
            .apply_auth(self.http.put(&inst_url))
            .json(&json!({ "value": sys }))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => Ok(()),
            Ok(r) => {
                debug!(
                    session_id = %session_id,
                    status = r.status().as_u16(),
                    "OpenCode session instructions entry endpoint returned non-2xx"
                );
                Err(anyhow!("HTTP {}", r.status().as_u16()))
            }
            Err(err) => {
                debug!(
                    session_id = %session_id,
                    "Failed to set OpenCode session instructions entry: {err}"
                );
                Err(err.into())
            }
        }
    }

    async fn set_model(&self, session_id: &str, model_spec: &str) -> Result<()> {
        let spec = model_spec.trim();
        let Some((provider_id, model_rest)) = spec.split_once('/') else {
            return Ok(());
        };
        let (model_id, variant) = match model_rest.split_once('#') {
            Some((id, var)) if !var.trim().is_empty() => (id, Some(var.trim())),
            _ => (model_rest, None),
        };
        let mut model_obj = serde_json::Map::new();
        model_obj.insert(
            "providerID".to_string(),
            Value::String(provider_id.to_string()),
        );
        model_obj.insert("id".to_string(), Value::String(model_id.to_string()));
        if let Some(v) = variant {
            model_obj.insert("variant".to_string(), Value::String(v.to_string()));
        }
        let model_url = format!("{}/api/session/{session_id}/model", self.base_url());
        match self
            .apply_auth(self.http.post(&model_url))
            .json(&json!({ "model": Value::Object(model_obj) }))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => {
                self.session_models
                    .lock()
                    .await
                    .insert(session_id.to_string(), spec.to_string());
                Ok(())
            }
            Ok(r) => {
                debug!(
                    session_id = %session_id,
                    model = %spec,
                    status = r.status().as_u16(),
                    "OpenCode session model switch returned non-2xx"
                );
                Err(anyhow!("HTTP {}", r.status().as_u16()))
            }
            Err(err) => {
                debug!(
                    session_id = %session_id,
                    model = %spec,
                    "Failed to switch OpenCode session model: {err}"
                );
                Err(err.into())
            }
        }
    }

    async fn get_session(&self, session_id: &str) -> Result<Value> {
        let url = format!("{}/api/session/{session_id}", self.base_url());
        let resp = self.apply_auth(self.http.get(&url)).send().await?;
        let raw = Self::parse_json_response(resp).await?;
        let data = unwrap_data(&raw).clone();
        if let Some(spec) = extract_session_model_spec(&data) {
            let sid = extract_session_id(&data).unwrap_or_else(|| session_id.to_string());
            self.session_models.lock().await.insert(sid, spec);
        }
        Ok(data)
    }

    async fn delete_session(&self, session_id: &str) -> Result<()> {
        let url = format!("{}/api/session/{session_id}", self.base_url());
        let resp = self.apply_auth(self.http.delete(&url)).send().await?;
        let _ = Self::parse_json_response(resp).await?;
        self.session_models.lock().await.remove(session_id);
        Ok(())
    }

    async fn list_messages(&self, session_id: &str) -> Result<Vec<Value>> {
        // Request ascending chronological order (opencode v2.6+ defaults to order=desc).
        let url = format!(
            "{}/api/session/{session_id}/message?order=asc",
            self.base_url()
        );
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
        // OpenCode v2.6+ switches per-session model via POST /api/session/{id}/model.
        if let Some(model_spec) = opts.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let default_model = self.config.full_working_model_id();
            let needs_switch = {
                let models = self.session_models.lock().await;
                match models.get(session_id) {
                    Some(prev) => {
                        prev != model_spec
                            && !(model_spec == default_model
                                && prev.split_once('#').map(|(base, _)| base)
                                    == Some(default_model.as_str()))
                    }
                    None => model_spec != default_model,
                }
            };
            if needs_switch {
                let _ = self.set_model(session_id, model_spec).await;
            }
        }

        // OpenCode v2.6.7 PromptInput accepts `{ text, delivery, files?, agents?, skills?, metadata?, resume? }`.
        // Model/effort/system are configured on the agent/session, not per-prompt.
        let url = format!("{}/api/session/{session_id}/prompt", self.base_url());
        let mut body = serde_json::Map::new();
        body.insert("text".to_string(), Value::String(text.to_string()));
        body.insert(
            "delivery".to_string(),
            Value::String(opts.delivery.as_str().to_string()),
        );

        let resp = self
            .apply_auth(self.http.post(&url))
            .json(&Value::Object(body))
            .send()
            .await?;
        let raw = Self::parse_json_response(resp).await?;
        Ok(extract_prompt_turn_id(&raw))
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
        let raw = Self::parse_json_response(resp).await?;
        Ok(unwrap_data(&raw).clone())
    }

    async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        decision: &ApprovalDecision,
    ) -> Result<Value> {
        // OpenCode v2.6+ route and Permission.Reply schema: { decision: "once"|"always"|"reject", message? }.
        let v2_payload = json!({
            "decision": decision.reply_value(),
            "message": decision.reason,
        });
        let primary = format!(
            "{}/api/session/{session_id}/permission/{request_id}/reply",
            self.base_url()
        );
        let resp = self
            .apply_auth(self.http.post(&primary))
            .json(&v2_payload)
            .send()
            .await?;
        if resp.status().as_u16() == 404 {
            let legacy_payload = json!({
                "reply": decision.reply_value(),
                "decision": if decision.approved { "allow" } else { "deny" },
                "sessionID": session_id,
                "reason": decision.reason,
            });
            let fallback = format!("{}/api/permission/{request_id}/reply", self.base_url());
            let resp2 = self
                .apply_auth(self.http.post(&fallback))
                .json(&legacy_payload)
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
        // OpenCode v2.6+ route and Form.Reply schema: { answer: { [key]: string | string[] } }.
        let answer_obj: serde_json::Map<String, Value> = answers
            .iter()
            .map(|(k, vals)| {
                let v = if vals.len() == 1 {
                    Value::String(vals[0].clone())
                } else {
                    json!(vals)
                };
                (k.clone(), v)
            })
            .collect();
        let v2_payload = json!({ "answer": Value::Object(answer_obj) });
        let primary = format!(
            "{}/api/session/{session_id}/form/{request_id}/reply",
            self.base_url()
        );
        let resp = self
            .apply_auth(self.http.post(&primary))
            .json(&v2_payload)
            .send()
            .await?;
        if resp.status().as_u16() == 404 {
            let legacy_payload = json!({
                "sessionID": session_id,
                "answers": answers,
            });
            let fallback1 = format!("{}/api/form/{request_id}/reply", self.base_url());
            let resp2 = self
                .apply_auth(self.http.post(&fallback1))
                .json(&legacy_payload)
                .send()
                .await?;
            if resp2.status().as_u16() == 404 {
                let fallback2 = format!("{}/api/question/{request_id}/reply", self.base_url());
                let resp3 = self
                    .apply_auth(self.http.post(&fallback2))
                    .json(&legacy_payload)
                    .send()
                    .await?;
                return Self::parse_json_response(resp3).await;
            }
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
    fail_next_prompt_session: Option<String>,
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

    pub async fn recorded_deleted_sessions(&self) -> Vec<String> {
        self.state.lock().await.deleted_sessions.clone()
    }

    pub async fn fail_next_prompt_for_session(&self, session_id: impl Into<String>) {
        self.state.lock().await.fail_next_prompt_session = Some(session_id.into());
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
        agent: Option<&str>,
    ) -> Result<String> {
        let id = format!("ses_mock_{}", self.seq.fetch_add(1, Ordering::SeqCst));
        self.state.lock().await.sessions.insert(
            id.clone(),
            json!({
                "id": id,
                "title": title.unwrap_or(""),
                "directory": cwd.unwrap_or("/workspace"),
                "system": system.unwrap_or(""),
                "agent": agent.unwrap_or(""),
            }),
        );
        Ok(id)
    }

    async fn switch_agent(&self, session_id: &str, agent: &str) -> Result<()> {
        if let Some(sess) = self.state.lock().await.sessions.get_mut(session_id) {
            if let Some(obj) = sess.as_object_mut() {
                obj.insert("agent".to_string(), Value::String(agent.to_string()));
            }
        }
        Ok(())
    }

    async fn set_instructions(&self, session_id: &str, instructions: &str) -> Result<()> {
        if let Some(sess) = self.state.lock().await.sessions.get_mut(session_id) {
            if let Some(obj) = sess.as_object_mut() {
                obj.insert("system".to_string(), Value::String(instructions.to_string()));
            }
        }
        Ok(())
    }

    async fn set_model(&self, session_id: &str, model_spec: &str) -> Result<()> {
        if let Some(sess) = self.state.lock().await.sessions.get_mut(session_id) {
            if let Some(obj) = sess.as_object_mut() {
                obj.insert("model".to_string(), Value::String(model_spec.to_string()));
            }
        }
        Ok(())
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
            if g.fail_next_prompt_session.as_deref() == Some(session_id) {
                g.fail_next_prompt_session = None;
                return Err(OpenCodeError {
                    status: 404,
                    message: format!("Session evicted: {session_id}"),
                    data: None,
                }
                .into());
            }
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
    tool_names: HashMap<String, String>,
    tool_started_at: HashMap<String, i64>,
    tool_args: HashMap<String, String>,
    started_tools: HashSet<String>,
    completed_tools: HashSet<String>,
    choice_filter: ChoiceBlockFilter,
    current_text_msg_id: Option<String>,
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
            tool_names: HashMap::new(),
            tool_started_at: HashMap::new(),
            tool_args: HashMap::new(),
            started_tools: HashSet::new(),
            completed_tools: HashSet::new(),
            choice_filter: ChoiceBlockFilter::new(),
            current_text_msg_id: None,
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
    runtime_tool_progress_feedback_sec: std::sync::RwLock<f64>,
    state: Option<StateStore>,
    backend: Mutex<Option<Arc<dyn OpenCodeBackend>>>,
    owns_backend: bool,
    lifecycle_lock: Mutex<()>,
    started: Arc<AtomicBool>,
    authenticated: Arc<AtomicBool>,
    account_info: Arc<std::sync::RwLock<String>>,
    extra_env: std::sync::RwLock<HashMap<String, String>>,
    session_instructions: Mutex<HashMap<String, String>>,
    session_models: Mutex<HashMap<String, String>>,
    active_turns: Arc<Mutex<HashMap<String, ActiveSessionTurn>>>,
    execution_finalized_sessions: Arc<Mutex<HashSet<String>>>,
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
    tool_call_event_callbacks: Arc<Mutex<Vec<ToolCallEventCallback>>>,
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
        let initial_tool_progress_sec = config.tool_progress_feedback_sec;
        Arc::new(Self {
            config,
            runtime_api_key: std::sync::RwLock::new(initial_api_key),
            runtime_workspace_id: std::sync::RwLock::new(initial_workspace_id),
            runtime_tool_progress_feedback_sec: std::sync::RwLock::new(initial_tool_progress_sec),
            state,
            backend: Mutex::new(backend),
            owns_backend,
            lifecycle_lock: Mutex::new(()),
            started: Arc::new(AtomicBool::new(false)),
            authenticated: Arc::new(AtomicBool::new(false)),
            account_info: Arc::new(std::sync::RwLock::new(String::new())),
            extra_env: std::sync::RwLock::new(HashMap::new()),
            session_instructions: Mutex::new(HashMap::new()),
            session_models: Mutex::new(HashMap::new()),
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            execution_finalized_sessions: Arc::new(Mutex::new(HashSet::new())),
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
            tool_call_event_callbacks: Arc::new(Mutex::new(Vec::new())),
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
        cfg.tool_progress_feedback_sec = self.tool_progress_feedback_sec();
        cfg
    }

    pub fn tool_progress_feedback_sec(&self) -> f64 {
        *self.runtime_tool_progress_feedback_sec.read().unwrap()
    }

    pub fn set_tool_progress_feedback_sec(&self, sec: f64) {
        if sec.is_finite() && sec > 0.0 {
            *self.runtime_tool_progress_feedback_sec.write().unwrap() = sec;
        }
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

    pub async fn on_tool_call_event(&self, cb: ToolCallEventCallback) {
        self.tool_call_event_callbacks.lock().await.push(cb);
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

    pub async fn set_approval_inner_timeout(&self, inner_timeout_sec: Option<f64>) {
        if let Some(cfg) = self.approval_handler.lock().await.as_mut() {
            cfg.inner_timeout_sec = inner_timeout_sec;
        }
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
        self.execution_finalized_sessions.lock().await.clear();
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
        self.create_session_with_agent(instructions, cwd, title, None)
            .await
    }

    pub async fn create_session_with_agent(
        &self,
        instructions: &str,
        cwd: Option<&str>,
        title: Option<&str>,
        agent: Option<&str>,
    ) -> Result<String> {
        let backend = self.active_backend().await?;
        let cwd_owned = cwd
            .map(ToString::to_string)
            .unwrap_or_else(|| self.config.workdir.to_string_lossy().to_string());
        let sys = (!instructions.trim().is_empty()).then_some(instructions);
        let session_id = backend
            .create_session(title, Some(&cwd_owned), sys, agent)
            .await?;
        if let Some(s) = sys {
            self.session_instructions
                .lock()
                .await
                .insert(session_id.clone(), s.to_string());
        }
        if let Some(expected) = agent
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|ag| expected_model_for_agent(&self.config, ag))
        {
            self.session_models
                .lock()
                .await
                .insert(session_id.clone(), expected);
        }
        Ok(session_id)
    }

    fn expected_model_for_agent(&self, agent: &str) -> Option<String> {
        expected_model_for_agent(&self.config, agent)
    }

    pub async fn resume_session(&self, session_id: &str, instructions: &str) -> Result<String> {
        self.resume_session_with_agent(session_id, instructions, None)
            .await
    }

    pub async fn resume_session_with_agent(
        &self,
        session_id: &str,
        instructions: &str,
        agent: Option<&str>,
    ) -> Result<String> {
        let backend = self.active_backend().await?;
        let raw = backend.get_session(session_id).await?;
        let resolved_id = extract_session_id(&raw).unwrap_or_else(|| session_id.to_string());
        if let Some(target_agent) = agent.map(str::trim).filter(|s| !s.is_empty()) {
            let current_agent = raw.get("agent").and_then(|v| v.as_str()).map(str::trim);
            if current_agent != Some(target_agent) {
                if let Err(err) = backend.switch_agent(&resolved_id, target_agent).await {
                    warn!(
                        session_id = %resolved_id,
                        agent = %target_agent,
                        "Failed to switch resumed OpenCode session agent: {err}"
                    );
                }
            }
            if let Some(expected_model) = self.expected_model_for_agent(target_agent) {
                if let Some(current_model) = extract_session_model_spec(&raw) {
                    if current_model != expected_model {
                        if let Err(err) = backend.set_model(&resolved_id, &expected_model).await {
                            warn!(
                                session_id = %resolved_id,
                                agent = %target_agent,
                                current_model = %current_model,
                                expected_model = %expected_model,
                                "Failed to sync resumed OpenCode session model override: {err}"
                            );
                        }
                    }
                }
                self.session_models
                    .lock()
                    .await
                    .insert(resolved_id.clone(), expected_model);
            }
        } else if let Some(current_model) = extract_session_model_spec(&raw) {
            self.session_models
                .lock()
                .await
                .insert(resolved_id.clone(), current_model);
        }
        let trimmed_instructions = instructions.trim();
        if !trimmed_instructions.is_empty() {
            let _ = backend
                .set_instructions(&resolved_id, trimmed_instructions)
                .await;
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
        self.session_models.lock().await.remove(session_id);
        self.active_turns.lock().await.remove(session_id);
        self.execution_finalized_sessions
            .lock()
            .await
            .remove(session_id);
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
            // Preserve the session's agent/resumed model (e.g. distinct front_model or brain_model)
            // instead of overwriting it back to working_model.
            let session_model = self.session_models.lock().await.get(session_id).cloned();
            opts.model = Some(session_model.unwrap_or_else(|| self.config.full_working_model_id()));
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
        self.execution_finalized_sessions
            .lock()
            .await
            .remove(session_id);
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
                            if let Some(ref tid) = turn_id {
                                if turn.current_text_msg_id.as_deref() != Some(tid.as_str())
                                    && !turn.visible_text.is_empty()
                                {
                                    turn.visible_text.clear();
                                    turn.choice_filter = ChoiceBlockFilter::new();
                                    turn.has_unflushed_text = false;
                                }
                            }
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
            .or_else(|| ev.data.get("data"))
            .filter(|v| v.is_object())
            .unwrap_or(&ev.data);

        let session_id = extract_event_session_id(props)
            .or_else(|| extract_event_session_id(&ev.data))
            .unwrap_or_default();
        let turn_id = props
            .get("assistantMessageID")
            .or_else(|| props.get("messageID"))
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
                        self.mark_turn_started(&session_id, turn_id).await;
                    }
                    "idle" => {
                        if !self
                            .execution_finalized_sessions
                            .lock()
                            .await
                            .remove(&session_id)
                        {
                            self.finalize_turn(&session_id, turn_id, props.clone()).await;
                        }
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
            "session.execution.started" | "session.step.started" => {
                self.mark_turn_started(&session_id, turn_id).await;
            }
            "session.execution.succeeded" | "session.execution.interrupted" => {
                self.execution_finalized_sessions
                    .lock()
                    .await
                    .insert(session_id.clone());
                self.finalize_turn(&session_id, turn_id, props.clone()).await;
            }
            "session.execution.failed" => {
                self.execution_finalized_sessions
                    .lock()
                    .await
                    .insert(session_id.clone());
                let err = props
                    .get("error")
                    .cloned()
                    .unwrap_or_else(|| json!("OpenCode session execution failed"));
                self.finalize_turn(&session_id, turn_id, json!({ "error": err }))
                    .await;
            }
            "session.idle" => {
                if !self
                    .execution_finalized_sessions
                    .lock()
                    .await
                    .remove(&session_id)
                {
                    self.finalize_turn(&session_id, turn_id, props.clone()).await;
                }
            }
            "session.error" => {
                let err = props
                    .get("error")
                    .cloned()
                    .unwrap_or_else(|| json!("OpenCode session error"));
                self.finalize_turn(&session_id, turn_id, json!({ "error": err }))
                    .await;
            }
            "session.compacted" | "session.compaction.ended" => {
                let cbs = self.session_compacted_callbacks.lock().await.clone();
                for cb in cbs {
                    cb(session_id.clone(), turn_id.clone()).await;
                }
            }
            "session.text.delta" => {
                let ordinal = props.get("ordinal").and_then(|v| v.as_u64()).unwrap_or(0);
                let msg_key = turn_id.as_deref().unwrap_or("msg");
                let part_key = format!("{msg_key}:text:{ordinal}");
                if let Some(delta) = props
                    .get("delta")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    {
                        let mut turns = self.active_turns.lock().await;
                        let turn = turns
                            .entry(session_id.clone())
                            .or_insert_with(|| ActiveSessionTurn::new(turn_id.clone()));
                        turn.text_by_part
                            .entry(part_key)
                            .or_default()
                            .push_str(delta);
                    }
                    self.handle_text_delta(&session_id, turn_id, delta).await;
                }
            }
            "session.text.ended" => {
                let ordinal = props.get("ordinal").and_then(|v| v.as_u64()).unwrap_or(0);
                let msg_key = turn_id.as_deref().unwrap_or("msg");
                let part_key = format!("{msg_key}:text:{ordinal}");
                if let Some(full) = props.get("text").and_then(|v| v.as_str()) {
                    let missing = {
                        let mut turns = self.active_turns.lock().await;
                        let turn = turns
                            .entry(session_id.clone())
                            .or_insert_with(|| ActiveSessionTurn::new(turn_id.clone()));
                        let prev = turn.text_by_part.entry(part_key).or_default();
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
                    };
                    if let Some(delta) = missing {
                        self.handle_text_delta(&session_id, turn_id, &delta).await;
                    }
                }
            }
            "session.reasoning.started" | "session.reasoning.delta" | "session.reasoning.ended" => {
                let ordinal = props.get("ordinal").and_then(|v| v.as_u64()).unwrap_or(0);
                let msg_key = turn_id.as_deref().unwrap_or("msg");
                let part_id = format!("{msg_key}:reasoning:{ordinal}");
                let explicit_delta = props
                    .get("delta")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                let full_text = props.get("text").and_then(|v| v.as_str());
                let (started_now, delta_to_emit, full_snapshot) = {
                    let mut turns = self.active_turns.lock().await;
                    let turn = turns
                        .entry(session_id.clone())
                        .or_insert_with(|| ActiveSessionTurn::new(turn_id.clone()));
                    let is_new = !turn.reasoning_by_part.contains_key(&part_id);
                    let prev = turn.reasoning_by_part.entry(part_id.clone()).or_default();
                    let delta = if let Some(d) = explicit_delta {
                        prev.push_str(d);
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
                if ev_type == "session.reasoning.ended" && !full_snapshot.trim().is_empty() {
                    let cbs = self.reasoning_completed_callbacks.lock().await.clone();
                    for cb in cbs {
                        cb(session_id.clone(), turn_id.clone(), full_snapshot.clone()).await;
                    }
                }
            }
            "session.tool.input.started" => {
                if let (Some(call_id), Some(name)) = (
                    props.get("id").and_then(|v| v.as_str()),
                    props.get("name").and_then(|v| v.as_str()),
                ) {
                    let mut turns = self.active_turns.lock().await;
                    let turn = turns
                        .entry(session_id.clone())
                        .or_insert_with(|| ActiveSessionTurn::new(turn_id.clone()));
                    turn.tool_names
                        .insert(call_id.to_string(), name.to_string());
                }
            }
            "session.tool.called" => {
                if let Some(call_id) = props.get("id").and_then(|v| v.as_str()) {
                    let tool_name = match props.get("name").and_then(|v| v.as_str()) {
                        Some(n) if !n.trim().is_empty() => n.to_string(),
                        _ => {
                            let turns = self.active_turns.lock().await;
                            turns
                                .get(&session_id)
                                .and_then(|t| t.tool_names.get(call_id))
                                .cloned()
                                .unwrap_or_else(|| "tool".to_string())
                        }
                    };
                    let part = json!({
                        "id": call_id,
                        "callID": call_id,
                        "tool": tool_name,
                        "state": {
                            "status": "running",
                            "input": props.get("input").cloned().unwrap_or(Value::Null),
                        }
                    });
                    self.handle_tool_part(&session_id, turn_id, call_id, &part)
                        .await;
                }
            }
            "session.tool.progress" => {
                if let Some(out) = props
                    .pointer("/metadata/output")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    let cbs = self.command_output_delta_callbacks.lock().await.clone();
                    for cb in cbs {
                        cb(session_id.clone(), turn_id.clone(), out.to_string()).await;
                    }
                }
            }
            "session.tool.success" | "session.tool.failed" => {
                if let Some(call_id) = props.get("id").and_then(|v| v.as_str()) {
                    let tool_name = match props.get("name").and_then(|v| v.as_str()) {
                        Some(n) if !n.trim().is_empty() => n.to_string(),
                        _ => {
                            let turns = self.active_turns.lock().await;
                            turns
                                .get(&session_id)
                                .and_then(|t| t.tool_names.get(call_id))
                                .cloned()
                                .unwrap_or_else(|| "tool".to_string())
                        }
                    };
                    let status = if ev_type == "session.tool.failed" {
                        "error"
                    } else {
                        "completed"
                    };
                    let mut state_map = serde_json::Map::new();
                    state_map.insert("status".to_string(), Value::String(status.to_string()));
                    for key in ["input", "output", "result", "content", "error", "metadata", "time"] {
                        if let Some(v) = props.get(key).filter(|v| !v.is_null()) {
                            state_map.insert(key.to_string(), v.clone());
                        }
                    }
                    let part = json!({
                        "id": call_id,
                        "callID": call_id,
                        "tool": tool_name,
                        "state": Value::Object(state_map),
                    });
                    self.handle_tool_part(&session_id, turn_id, call_id, &part)
                        .await;
                }
            }
            "session.step.ended" => {
                if let Some(usage) = parse_session_token_usage(props) {
                    let cbs = self.token_usage_callbacks.lock().await.clone();
                    for cb in cbs {
                        cb(session_id.clone(), turn_id.clone(), usage).await;
                    }
                }
            }
            "session.step.failed" => {
                if let Some(usage) = parse_session_token_usage(props) {
                    let cbs = self.token_usage_callbacks.lock().await.clone();
                    for cb in cbs {
                        cb(session_id.clone(), turn_id.clone(), usage).await;
                    }
                }
                if let Some(err) = props.get("error") {
                    warn!(session_id = %session_id, "OpenCode step failed: {err}");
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
                                    let switched_msg = msg_id
                                        .as_deref()
                                        .is_some_and(|id| t.current_text_msg_id.as_deref() != Some(id));
                                    if (t.visible_text.is_empty() || switched_msg) && !clean.is_empty() {
                                        t.visible_text = clean.clone();
                                        if msg_id.is_some() {
                                            t.current_text_msg_id = msg_id.clone();
                                        }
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
            "form.asked" | "question.asked" | "form.created" => {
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

    async fn mark_turn_started(&self, session_id: &str, turn_id: Option<String>) {
        self.execution_finalized_sessions
            .lock()
            .await
            .remove(session_id);
        let emit = {
            let mut turns = self.active_turns.lock().await;
            let t = turns
                .entry(session_id.to_string())
                .or_insert_with(|| ActiveSessionTurn::new(turn_id.clone()));
            if let Some(ref tid) = turn_id {
                t.seen_message_ids.insert(tid.clone());
                if t.turn_id.is_none() {
                    t.turn_id = Some(tid.clone());
                }
            }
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
                cb(session_id.to_string(), turn_id.clone()).await;
            }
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
                let tid_trimmed = tid.trim();
                if !tid_trimmed.is_empty() {
                    if turn.current_text_msg_id.as_deref() != Some(tid_trimmed)
                        && !turn.visible_text.is_empty()
                    {
                        turn.visible_text.clear();
                        turn.choice_filter = ChoiceBlockFilter::new();
                        turn.has_unflushed_text = false;
                    }
                    turn.current_text_msg_id = Some(tid_trimmed.to_string());
                }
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
        let input_val = state_obj
            .get("input")
            .or_else(|| part.get("arguments"))
            .filter(|v| has_nonempty_input(v));
        let args_json = input_val
            .and_then(|v| serde_json::to_string(v).ok())
            .filter(|s| !s.is_empty() && s != "null");
        let now_ms = chrono::Utc::now().timestamp_millis();
        let part_start_ms = state_obj
            .pointer("/time/start")
            .or_else(|| part.pointer("/time/start"))
            .and_then(|v| v.as_i64());
        let part_end_ms = state_obj
            .pointer("/time/end")
            .or_else(|| part.pointer("/time/end"))
            .and_then(|v| v.as_i64());

        if matches!(status, "pending" | "running") {
            let (is_new, args_upgraded, started_at_ms, stored_args) = {
                let mut turns = self.active_turns.lock().await;
                let turn = turns
                    .entry(session_id.to_string())
                    .or_insert_with(|| ActiveSessionTurn::new(turn_id.clone()));
                let started_ms = *turn
                    .tool_started_at
                    .entry(call_id.to_string())
                    .or_insert_with(|| part_start_ms.unwrap_or(now_ms));
                let had_prev_args = turn.tool_args.contains_key(call_id);
                if let Some(ref a) = args_json {
                    turn.tool_args.insert(call_id.to_string(), a.clone());
                }
                let a = turn
                    .tool_args
                    .get(call_id)
                    .cloned()
                    .or_else(|| args_json.clone());
                let inserted_new = turn.started_tools.insert(call_id.to_string());
                if inserted_new && !turn.visible_text.is_empty() {
                    turn.visible_text.clear();
                    turn.choice_filter = ChoiceBlockFilter::new();
                    turn.has_unflushed_text = false;
                }
                (
                    inserted_new,
                    !inserted_new && !had_prev_args && args_json.is_some(),
                    started_ms,
                    a,
                )
            };
            let effective_input: Option<Value> = input_val.cloned().or_else(|| {
                stored_args
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            });
            let normalized_item =
                normalize_tool_part_to_item(call_id, tool_name, status, effective_input.as_ref());
            let (tool_kind, is_shell, event_name) =
                classify_normalized_tool(tool_name, &normalized_item);
            let shell_command =
                extract_shell_command(tool_name, &normalized_item, effective_input.as_ref());
            if is_new || args_upgraded {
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
                }
                let tc_ev = ToolCallEvent {
                    call_id: call_id.to_string(),
                    name: event_name.clone(),
                    kind: tool_kind.to_string(),
                    args_json: stored_args,
                    result_preview: None,
                    command: shell_command,
                    exit_code: None,
                    error: None,
                    status: "running".to_string(),
                    started_at_ms,
                    finished_at_ms: None,
                    duration_ms: None,
                };
                let tc_cbs = self.tool_call_event_callbacks.lock().await.clone();
                for cb in tc_cbs {
                    cb(session_id.to_string(), turn_id.clone(), tc_ev.clone()).await;
                }
            }
            if is_new {
                // Schedule tool progress feedback timer if the tool runs longer than threshold.
                let call_key = format!("{session_id}:{call_id}");
                let mut timers = self.tool_timers.lock().await;
                if let std::collections::hash_map::Entry::Vacant(entry) = timers.entry(call_key) {
                    let delay = Duration::from_secs_f64(
                        self.tool_progress_feedback_sec().max(0.01),
                    );
                    let callbacks = Arc::clone(&self.tool_progress_callbacks);
                    let timers_ref = Arc::clone(&self.tool_timers);
                    let key_clone = entry.key().clone();
                    let sid = session_id.to_string();
                    let tid = turn_id.clone();
                    let label = format!("Выполняю {event_name}");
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
            let (first_complete, started_at_ms, stored_args) = {
                let mut turns = self.active_turns.lock().await;
                let turn = turns
                    .entry(session_id.to_string())
                    .or_insert_with(|| ActiveSessionTurn::new(turn_id.clone()));
                let started_ms = turn
                    .tool_started_at
                    .remove(call_id)
                    .or(part_start_ms)
                    .unwrap_or(now_ms);
                let prev_args = turn.tool_args.remove(call_id);
                let inserted_new_tool = turn.started_tools.insert(call_id.to_string());
                let first_complete = turn.completed_tools.insert(call_id.to_string());
                if inserted_new_tool && !turn.visible_text.is_empty() {
                    turn.visible_text.clear();
                    turn.choice_filter = ChoiceBlockFilter::new();
                    turn.has_unflushed_text = false;
                }
                (
                    first_complete,
                    started_ms,
                    args_json.or(prev_args),
                )
            };
            if first_complete {
                // Recover start-time input before building normalized_item so completed summaries
                // and codemode `execute` unwrapping retain real arguments instead of bare "completed".
                let effective_input: Option<Value> = input_val.cloned().or_else(|| {
                    stored_args
                        .as_deref()
                        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                });
                let normalized_item = normalize_tool_part_to_item(
                    call_id,
                    tool_name,
                    status,
                    effective_input.as_ref(),
                );
                let (tool_kind, _, fallback_name) =
                    classify_normalized_tool(tool_name, &normalized_item);
                let (name, summary) = extract_tool_call_summary(&normalized_item)
                    .unwrap_or_else(|| (fallback_name, status.to_string()));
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
                let finished_at_ms = part_end_ms.unwrap_or(now_ms);
                let norm_status = if matches!(status, "error" | "failed") {
                    "failed"
                } else {
                    "completed"
                };
                let shell_command =
                    extract_shell_command(tool_name, &normalized_item, effective_input.as_ref());
                let exit_code = extract_exit_code(state_obj, part);
                let tool_error = extract_tool_error(state_obj, part);
                let result_preview = extract_tool_output_preview(state_obj, part);
                let tc_ev = ToolCallEvent {
                    call_id: call_id.to_string(),
                    name,
                    kind: tool_kind.to_string(),
                    args_json: stored_args,
                    result_preview,
                    command: shell_command,
                    exit_code,
                    error: tool_error,
                    status: norm_status.to_string(),
                    started_at_ms,
                    finished_at_ms: Some(finished_at_ms),
                    duration_ms: Some(finished_at_ms.saturating_sub(started_at_ms).max(0)),
                };
                let tc_cbs = self.tool_call_event_callbacks.lock().await.clone();
                for cb in tc_cbs {
                    cb(session_id.to_string(), turn_id.clone(), tc_ev.clone()).await;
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
            .or_else(|| params.pointer("/source/messageID"))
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
            .or_else(|| params.get("message"))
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
        let params = params
            .get("form")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or(params);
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

/// Unwrap OpenCode v2.6+ `{"data": ...}` response envelopes while preserving flat JSON.
fn unwrap_data(val: &Value) -> &Value {
    val.get("data")
        .filter(|v| v.is_object() || v.is_array())
        .unwrap_or(val)
}

fn extract_prompt_turn_id(val: &Value) -> String {
    let data = unwrap_data(val);
    data.get("id")
        .or_else(|| data.get("messageID"))
        .or_else(|| data.get("turnId"))
        .or_else(|| data.pointer("/info/id"))
        .or_else(|| data.pointer("/message/id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("turn-{}", &Uuid::new_v4().simple().to_string()[..8]))
}

fn extract_session_id(val: &Value) -> Option<String> {
    let val = unwrap_data(val);
    val.get("id")
        .or_else(|| val.get("sessionID"))
        .or_else(|| val.get("sessionId"))
        .or_else(|| val.pointer("/session/id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn extract_session_model_spec(val: &Value) -> Option<String> {
    let val = unwrap_data(val);
    let model = val.get("model")?;
    if let Some(s) = model.as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    let obj = model.as_object()?;
    let provider = obj
        .get("providerID")
        .or_else(|| obj.get("providerId"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let id = obj
        .get("id")
        .or_else(|| obj.get("modelID"))
        .or_else(|| obj.get("modelId"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let variant = obj
        .get("variant")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    Some(match variant {
        Some(v) => format!("{provider}/{id}#{v}"),
        None => format!("{provider}/{id}"),
    })
}

fn extract_event_session_id(val: &Value) -> Option<String> {
    val.get("sessionID")
        .or_else(|| val.get("sessionId"))
        .or_else(|| val.pointer("/part/sessionID"))
        .or_else(|| val.pointer("/info/sessionID"))
        .or_else(|| val.pointer("/session/id"))
        .or_else(|| val.pointer("/form/sessionID"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn message_role(msg: &Value) -> &str {
    msg.pointer("/info/role")
        .or_else(|| msg.get("role"))
        .or_else(|| msg.get("type"))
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
    for key in ["parts", "content"] {
        if let Some(parts) = msg.get(key).and_then(|v| v.as_array()) {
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
    }
    msg.get("text")
        .or_else(|| msg.pointer("/info/text"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn value_to_preview_string(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Array(arr) => {
            if arr.is_empty() {
                return None;
            }
            let text_blocks: Vec<&str> = arr
                .iter()
                .filter_map(|item| {
                    item.as_str().or_else(|| {
                        item.get("text")
                            .or_else(|| item.get("output"))
                            .and_then(|t| t.as_str())
                    })
                })
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if !text_blocks.is_empty() {
                Some(text_blocks.join("\n"))
            } else {
                serde_json::to_string(v).ok().filter(|s| s != "[]")
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                return None;
            }
            if let Some(msg) = map
                .get("message")
                .or_else(|| map.get("text"))
                .or_else(|| map.get("output"))
                .and_then(|t| t.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(msg.to_string());
            }
            serde_json::to_string(v).ok().filter(|s| s != "{}")
        }
        other => Some(other.to_string()),
    }
}

fn extract_tool_output_preview(state_obj: &Value, part: &Value) -> Option<String> {
    let output_candidates: [Option<&Value>; 8] = [
        state_obj.get("output"),
        part.get("output"),
        state_obj.get("result"),
        part.get("result"),
        state_obj.get("content"),
        part.get("content"),
        state_obj.pointer("/metadata/output"),
        part.pointer("/metadata/output"),
    ];
    for cand in output_candidates.into_iter().flatten() {
        if let Some(text) = value_to_preview_string(cand) {
            return Some(text);
        }
    }
    extract_tool_error(state_obj, part)
}

fn extract_tool_error(state_obj: &Value, part: &Value) -> Option<String> {
    for cand in [state_obj.get("error"), part.get("error")].into_iter().flatten() {
        if let Some(text) = value_to_preview_string(cand) {
            return Some(text);
        }
    }
    None
}

fn extract_exit_code(state_obj: &Value, part: &Value) -> Option<i32> {
    let candidates = [
        state_obj.pointer("/metadata/exitCode"),
        state_obj.pointer("/metadata/exit_code"),
        state_obj.pointer("/metadata/exit"),
        state_obj.get("exitCode"),
        state_obj.get("exit_code"),
        part.pointer("/metadata/exitCode"),
        part.pointer("/metadata/exit_code"),
        part.get("exitCode"),
        part.get("exit_code"),
    ];
    for cand in candidates.into_iter().flatten() {
        if let Some(code) = cand.as_i64().and_then(|v| i32::try_from(v).ok()) {
            return Some(code);
        }
    }
    None
}

fn extract_command_from_value(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Array(arr) => {
            let joined = arr
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            (!joined.is_empty()).then_some(joined)
        }
        Value::Object(map) => {
            for key in ["command", "cmd", "script"] {
                if let Some(inner) = map.get(key) {
                    if let Some(cmd) = extract_command_from_value(inner) {
                        return Some(cmd);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn extract_shell_command(
    raw_tool_name: &str,
    normalized_item: &Value,
    input: Option<&Value>,
) -> Option<String> {
    let is_command = normalized_item.get("type").and_then(|v| v.as_str())
        == Some("commandExecution")
        || matches!(
            raw_tool_name.to_ascii_lowercase().as_str(),
            "bash" | "shell" | "command" | "commandexecution"
        );
    if !is_command {
        return None;
    }
    normalized_item
        .get("command")
        .and_then(extract_command_from_value)
        .or_else(|| input.and_then(extract_command_from_value))
}

fn has_nonempty_input(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Object(m) => !m.is_empty(),
        Value::String(s) => !s.trim().is_empty(),
        _ => true,
    }
}

fn classify_normalized_tool(raw_tool_name: &str, normalized_item: &Value) -> (&'static str, bool, String) {
    let raw_lower = raw_tool_name.to_ascii_lowercase();
    let is_codemode = raw_lower == "execute"
        || raw_lower == "codemode_execute"
        || raw_lower.ends_with("/execute");
    match normalized_item.get("type").and_then(|v| v.as_str()).unwrap_or("") {
        "commandExecution" => {
            let unwrapped_label = normalized_item
                .get("label")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let name = if let Some(lbl) = unwrapped_label {
                lbl.to_string()
            } else if is_codemode {
                "shell".to_string()
            } else {
                raw_tool_name.to_string()
            };
            ("command", true, name)
        }
        "webSearch" => {
            let name = if is_codemode {
                normalized_item
                    .get("tool")
                    .and_then(|v| v.as_str())
                    .unwrap_or("web_search")
                    .to_string()
            } else {
                raw_tool_name.to_string()
            };
            ("web_search", false, name)
        }
        _ => {
            let name = if is_codemode {
                normalized_item
                    .get("tool")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(raw_tool_name)
                    .to_string()
            } else {
                raw_tool_name.to_string()
            };
            ("tool", false, name)
        }
    }
}

fn extract_js_string_literal(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let quote = *bytes.get(i)?;
    if !matches!(quote, b'"' | b'\'' | b'`') {
        return None;
    }
    i += 1;
    let mut out = String::new();
    let mut escaped = false;
    for ch in s[i..].chars() {
        if escaped {
            match ch {
                'n' => out.push(' '),
                't' => out.push(' '),
                other => out.push(other),
            }
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch as u32 == quote as u32 {
            return Some(out);
        }
        out.push(ch);
    }
    (!out.is_empty()).then_some(out)
}

fn extract_agent_browser_summary(text: &str) -> Option<(String, String)> {
    let idx = text.find("agent-browser")?;
    let after = &text[idx + "agent-browser".len()..];
    let mut raw_args = String::new();
    let mut prev_escape = false;
    for ch in after.chars() {
        if prev_escape {
            if matches!(ch, '"' | '\'' | '\\') {
                raw_args.push(ch);
            }
            prev_escape = false;
            continue;
        }
        if ch == '\\' {
            prev_escape = true;
            continue;
        }
        if matches!(ch, '"' | '\'' | '`' | '\n' | '\r' | ';' | '|' | '&' | ')') {
            break;
        }
        raw_args.push(ch);
    }
    let collapsed = raw_args
        .split_whitespace()
        .map(|tok| {
            tok.strip_prefix("https://")
                .or_else(|| tok.strip_prefix("http://"))
                .unwrap_or(tok)
                .trim_end_matches('/')
        })
        .collect::<Vec<_>>()
        .join(" ");
    let full_cmd = if raw_args.trim().is_empty() {
        "agent-browser".to_string()
    } else {
        format!("agent-browser {}", raw_args.trim())
    };
    let label = if collapsed.is_empty() {
        "agent-browser".to_string()
    } else {
        format!("agent-browser: {}", truncate_chars(&collapsed, 72))
    };
    Some((label, truncate_chars(&full_cmd, 2048)))
}

fn extract_shell_command_from_code(code: &str, after_call: &str) -> Option<String> {
    for key in ["command:", "\"command\":", "'command':", "cmd:", "\"cmd\":", "'cmd':"] {
        if let Some(pos) = after_call.find(key) {
            if let Some(val) = extract_js_string_literal(&after_call[pos + key.len()..]) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    if let Some(val) = extract_js_string_literal(after_call) {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let compact = code.split_whitespace().collect::<Vec<_>>().join(" ");
    (!compact.is_empty()).then(|| truncate_chars(&compact, 512))
}

fn extract_first_codemode_tool_call(code: &str) -> Option<(String, &str)> {
    let mut rest = code;
    while let Some(pos) = rest.find("tools") {
        let tail = &rest[pos + "tools".len()..];
        let mut chars = tail.chars();
        match chars.next() {
            Some('.') => {
                let after_dot = &tail[1..];
                let name_len = after_dot
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                    .unwrap_or(after_dot.len());
                if name_len > 0 {
                    let name = &after_dot[..name_len];
                    let after_name = after_dot[name_len..].trim_start();
                    if let Some(args_tail) = after_name.strip_prefix('(') {
                        return Some((name.to_string(), args_tail));
                    }
                }
                rest = after_dot;
            }
            Some('[') => {
                let after_bracket = &tail[1..];
                if let Some(name) = extract_js_string_literal(after_bracket) {
                    if let Some(close_idx) = after_bracket.find(']') {
                        let after_close = after_bracket[close_idx + 1..].trim_start();
                        if let Some(args_tail) = after_close.strip_prefix('(') {
                            return Some((name, args_tail));
                        }
                    }
                }
                rest = after_bracket;
            }
            _ => {
                rest = tail;
            }
        }
    }
    None
}

// shortcut: codemode `execute` unwrapping uses lexical extraction on `input.code` rather than full JS AST parsing; upgrade if OpenCode exposes structured inner tool events
fn unwrap_codemode_execute_to_item(
    call_id: &str,
    status: &str,
    input: Option<&Value>,
) -> Option<Value> {
    let code = input
        .and_then(|v| {
            v.get("code")
                .or_else(|| v.get("script"))
                .and_then(|c| c.as_str())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())?;

    if let Some((label, full_cmd)) = extract_agent_browser_summary(code) {
        return Some(json!({
            "id": call_id,
            "type": "commandExecution",
            "label": label,
            "command": full_cmd,
            "status": status,
        }));
    }

    if let Some((inner_name, args_tail)) = extract_first_codemode_tool_call(code) {
        let lower_inner = inner_name.to_ascii_lowercase();
        if matches!(lower_inner.as_str(), "shell" | "bash" | "command" | "exec") {
            let cmd = extract_shell_command_from_code(code, args_tail).unwrap_or_default();
            if let Some((label, full_cmd)) = extract_agent_browser_summary(&cmd) {
                return Some(json!({
                    "id": call_id,
                    "type": "commandExecution",
                    "label": label,
                    "command": full_cmd,
                    "status": status,
                }));
            }
            return Some(json!({
                "id": call_id,
                "type": "commandExecution",
                "command": cmd,
                "status": status,
            }));
        }
        let args_brief = args_tail
            .split('\n')
            .next()
            .unwrap_or("")
            .trim()
            .trim_end_matches(|c| matches!(c, ')' | ';'))
            .trim();
        let args_val = if args_brief.is_empty() {
            Value::Null
        } else {
            Value::String(truncate_chars(args_brief, 100))
        };
        return Some(json!({
            "id": call_id,
            "type": "mcpToolCall",
            "tool": inner_name,
            "arguments": args_val,
            "status": status,
        }));
    }
    None
}

fn normalize_tool_part_to_item(
    call_id: &str,
    tool_name: &str,
    status: &str,
    input: Option<&Value>,
) -> Value {
    let lower = tool_name.to_ascii_lowercase();
    if lower == "execute" || lower == "codemode_execute" || lower.ends_with("/execute") {
        if let Some(unwrapped) = unwrap_codemode_execute_to_item(call_id, status, input) {
            return unwrapped;
        }
    }
    if matches!(lower.as_str(), "bash" | "shell" | "command" | "commandexecution") {
        let cmd = input.and_then(extract_command_from_value).unwrap_or_default();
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
            .or_else(|| obj.get("key"))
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
            .or_else(|| obj.get("title"))
            .or_else(|| obj.get("description"))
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
            let label = item
                .get("label")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("shell");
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
            Some((label.to_string(), summary))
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
            command: None,
        }),
        "mcpToolCall" | "mcp_tool_call" | "tool" => {
            let tool = item
                .get("tool")
                .or_else(|| item.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("mcp_tool");
            let lower_tool = tool.to_ascii_lowercase();
            if lower_tool == "execute"
                || lower_tool == "codemode_execute"
                || lower_tool.ends_with("/execute")
            {
                if let Some(unwrapped) = unwrap_codemode_execute_to_item(
                    &item_id,
                    "running",
                    item.get("arguments").or_else(|| item.get("input")),
                ) {
                    return describe_started_item(&unwrapped);
                }
            }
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
                command: None,
            })
        }
        "commandExecution" | "command_execution" => {
            let label = item
                .get("label")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("shell")
                .to_string();
            let raw_cmd = item.get("command").and_then(extract_command_from_value);
            let detail = raw_cmd.as_deref().map(|s| truncate_chars(s, 100));
            Some(StartedItemInfo {
                item_id,
                kind: ThinkingStepKind::Command,
                label,
                detail,
                command: raw_cmd,
            })
        }
        "fileChange" | "file_change" => Some(StartedItemInfo {
            item_id,
            kind: ThinkingStepKind::Tool,
            label: "file_change".to_string(),
            detail: None,
            command: None,
        }),
        "webSearch" | "web_search" | "web_search_call" => {
            let (label, detail) = extract_web_search_label_and_detail(item);
            Some(StartedItemInfo {
                item_id,
                kind: ThinkingStepKind::Tool,
                label,
                detail,
                command: None,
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

    #[test]
    fn unwraps_v2_6_data_envelope_and_preserves_flat_json() {
        let wrapped_session = json!({
            "data": {
                "id": "ses_d55fa0a36ffeCwybbyt69buwQf",
                "title": "voice_main",
                "location": { "directory": "/workspace" }
            }
        });
        assert_eq!(
            extract_session_id(&wrapped_session).as_deref(),
            Some("ses_d55fa0a36ffeCwybbyt69buwQf")
        );
        assert_eq!(
            extract_session_id(&json!({ "id": "ses_flat_1" })).as_deref(),
            Some("ses_flat_1")
        );

        let wrapped_prompt = json!({
            "data": {
                "id": "msg_2aa0b4dfa0019j3dnw1ktG3IZ5",
                "sessionID": "ses_d55fa0a36ffeCwybbyt69buwQf",
                "type": "user",
                "payload": { "text": "Привет" },
                "delivery": "steer"
            }
        });
        assert_eq!(
            extract_prompt_turn_id(&wrapped_prompt),
            "msg_2aa0b4dfa0019j3dnw1ktG3IZ5"
        );
        assert_eq!(
            extract_prompt_turn_id(&json!({ "id": "msg_flat_1" })),
            "msg_flat_1"
        );

        let v2_assistant_msg = json!({
            "id": "msg_asst_1",
            "type": "assistant",
            "time": { "created": 1000, "completed": 2000 },
            "finish": "stop",
            "content": [
                { "type": "reasoning", "text": "Thinking" },
                { "type": "text", "text": "Готово!" }
            ]
        });
        assert_eq!(message_role(&v2_assistant_msg), "assistant");
        assert_eq!(message_id(&v2_assistant_msg).as_deref(), Some("msg_asst_1"));
        assert_eq!(extract_message_text(&v2_assistant_msg), "Готово!");

        let v2_user_msg = json!({
            "id": "msg_user_1",
            "type": "user",
            "text": "Привет"
        });
        assert_eq!(message_role(&v2_user_msg), "user");
    }

    #[tokio::test]
    async fn client_dispatches_v2_6_sse_events_and_reconnect_recovery() {
        let mock = InMemoryMockOpenCodeBackend::new(false);
        let cfg = OpenCodeConfig {
            permission_mode: "ask".to_string(),
            ..OpenCodeConfig::default()
        };
        let client = OpenCodeClient::new(
            cfg,
            None,
            Some(Arc::clone(&mock) as Arc<dyn OpenCodeBackend>),
        );

        let deltas = Arc::new(Mutex::new(Vec::<String>::new()));
        let reasoning_done = Arc::new(Mutex::new(Vec::<String>::new()));
        let tools_done = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let tokens_seen = Arc::new(Mutex::new(Vec::<u64>::new()));
        let completed_msgs = Arc::new(Mutex::new(Vec::<String>::new()));
        let turns_done = Arc::new(Mutex::new(0usize));
        let compacted = Arc::new(Mutex::new(0usize));

        let d = Arc::clone(&deltas);
        client
            .on_agent_delta(Arc::new(move |_sid, _tid, delta| {
                let d = Arc::clone(&d);
                Box::pin(async move { d.lock().await.push(delta) })
            }))
            .await;

        let rd = Arc::clone(&reasoning_done);
        client
            .on_reasoning_completed(Arc::new(move |_sid, _tid, text| {
                let rd = Arc::clone(&rd);
                Box::pin(async move { rd.lock().await.push(text) })
            }))
            .await;

        let td = Arc::clone(&tools_done);
        client
            .on_tool_completed(Arc::new(move |_sid, _tid, name, summary| {
                let td = Arc::clone(&td);
                Box::pin(async move { td.lock().await.push((name, summary)) })
            }))
            .await;

        let tk = Arc::clone(&tokens_seen);
        client
            .on_token_usage(Arc::new(move |_sid, _tid, usage| {
                let tk = Arc::clone(&tk);
                Box::pin(async move { tk.lock().await.push(usage.last_total_tokens) })
            }))
            .await;

        let cm = Arc::clone(&completed_msgs);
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

        let tr = Arc::clone(&turns_done);
        client
            .on_turn_completed(Arc::new(move |_sid, _tid, _params| {
                let tr = Arc::clone(&tr);
                Box::pin(async move { *tr.lock().await += 1 })
            }))
            .await;

        let cp = Arc::clone(&compacted);
        client
            .on_session_compacted(Arc::new(move |_sid, _tid| {
                let cp = Arc::clone(&cp);
                Box::pin(async move { *cp.lock().await += 1 })
            }))
            .await;

        client
            .set_approval_handler(
                Arc::new(|req| {
                    Box::pin(async move {
                        assert_eq!(req.command, "bash");
                        assert_eq!(req.reason, "Run command");
                        ApprovalDecision {
                            approved: true,
                            reason: "ok".to_string(),
                        }
                    })
                }),
                Some(5.0),
            )
            .await;

        client
            .set_user_input_handler(Arc::new(|req| {
                Box::pin(async move {
                    assert_eq!(req.request_id, "frm_1");
                    assert_eq!(req.questions.len(), 1);
                    assert_eq!(req.questions[0].id, "genre");
                    let mut ans = HashMap::new();
                    ans.insert("genre".to_string(), vec!["Jazz".to_string()]);
                    ans
                })
            }))
            .await;

        assert!(client.start().await.unwrap());
        let sid = client.create_session("System", None, Some("Voice")).await.unwrap();
        let _tid = client
            .send_prompt(&sid, "Play jazz", PromptOptions::default())
            .await
            .unwrap();

        // Real opencode v2.6.7 SSE frames have event=None and payload under data["data"].
        for payload in [
            json!({ "type": "session.execution.started", "data": { "sessionID": sid } }),
            json!({ "type": "session.step.started", "data": { "sessionID": sid, "assistantMessageID": "msg_v2_1" } }),
            json!({ "type": "session.reasoning.started", "data": { "sessionID": sid, "assistantMessageID": "msg_v2_1", "ordinal": 0 } }),
            json!({ "type": "session.reasoning.delta", "data": { "sessionID": sid, "assistantMessageID": "msg_v2_1", "ordinal": 0, "delta": "Checking music" } }),
            json!({ "type": "session.reasoning.ended", "data": { "sessionID": sid, "assistantMessageID": "msg_v2_1", "ordinal": 0, "text": "Checking music" } }),
            json!({ "type": "session.tool.input.started", "data": { "sessionID": sid, "assistantMessageID": "msg_v2_1", "id": "call_v2_1", "name": "engram-media_play" } }),
            json!({ "type": "session.tool.called", "data": { "sessionID": sid, "assistantMessageID": "msg_v2_1", "id": "call_v2_1", "input": { "query": "jazz" }, "executed": true } }),
            json!({ "type": "permission.asked", "data": { "id": "per_1", "sessionID": sid, "action": "bash", "resources": ["ls"], "message": "Run command" } }),
            json!({ "type": "form.created", "data": { "form": { "id": "frm_1", "sessionID": sid, "title": "Pick genre", "fields": [{ "key": "genre", "type": "string", "title": "Genre" }] } } }),
            json!({ "type": "session.tool.success", "data": { "sessionID": sid, "assistantMessageID": "msg_v2_1", "id": "call_v2_1", "content": [], "executed": true } }),
            json!({ "type": "session.text.delta", "data": { "sessionID": sid, "assistantMessageID": "msg_v2_1", "ordinal": 0, "delta": "Включаю " } }),
            json!({ "type": "session.text.delta", "data": { "sessionID": sid, "assistantMessageID": "msg_v2_1", "ordinal": 0, "delta": "джаз." } }),
            json!({ "type": "session.text.ended", "data": { "sessionID": sid, "assistantMessageID": "msg_v2_1", "ordinal": 0, "text": "Включаю джаз." } }),
            json!({ "type": "session.step.ended", "data": { "sessionID": sid, "assistantMessageID": "msg_v2_1", "finish": "stop", "cost": 0, "tokens": { "input": 120, "output": 30, "reasoning": 10, "cache": { "read": 40, "write": 0 } } } }),
            json!({ "type": "session.execution.succeeded", "data": { "sessionID": sid } }),
            // Trailing session.idle after session.execution.succeeded must not double-complete.
            json!({ "type": "session.idle", "data": { "sessionID": sid } }),
            json!({ "type": "session.compaction.ended", "data": { "sessionID": sid, "reason": "manual", "text": "summary" } }),
        ] {
            mock.emit_event(OpenCodeSseEvent {
                event: None,
                id: None,
                data: payload,
            })
            .await;
        }

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(deltas.lock().await.concat(), "Включаю джаз.");
        assert_eq!(*reasoning_done.lock().await, vec!["Checking music"]);
        assert_eq!(tools_done.lock().await.len(), 1);
        assert_eq!(tools_done.lock().await[0].0, "engram-media_play");
        assert_eq!(*tokens_seen.lock().await, vec![150]);
        assert_eq!(*completed_msgs.lock().await, vec!["Включаю джаз."]);
        assert_eq!(*turns_done.lock().await, 1);
        assert_eq!(*compacted.lock().await, 1);
        assert_eq!(mock.recorded_permission_replies().await.len(), 1);
        assert_eq!(mock.recorded_form_replies().await.len(), 1);

        // Verify v2.6.7 GET /message reconnect recovery with `type: "user" | "assistant"` and `content`.
        let _tid2 = client
            .send_prompt(&sid, "Погода?", PromptOptions::default())
            .await
            .unwrap();
        mock.set_session_messages(
            &sid,
            vec![
                json!({ "id": "msg_u2", "type": "user", "text": "Погода?" }),
                json!({
                    "id": "msg_v2_2",
                    "type": "assistant",
                    "time": { "created": 1000, "completed": 2000 },
                    "finish": "stop",
                    "content": [{ "type": "text", "text": "Тепло и ясно." }]
                }),
                json!({ "id": "msg_idle_2", "type": "idle", "outcome": "succeeded" }),
            ],
        )
        .await;
        mock.emit_reconnected().await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(*turns_done.lock().await, 2);
        assert!(deltas.lock().await.concat().contains("Тепло и ясно."));

        client.stop().await;
    }

    #[tokio::test]
    async fn managed_http_backend_handles_v2_6_wrapped_rest_responses_and_routes() {
        use axum::{
            extract::Query,
            http::StatusCode,
            routing::{get, post, put},
            Json, Router,
        };

        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let s1 = Arc::clone(&seen);
        let s2 = Arc::clone(&seen);
        let s3 = Arc::clone(&seen);
        let s4 = Arc::clone(&seen);
        let s5 = Arc::clone(&seen);
        let s6 = Arc::clone(&seen);
        let s7 = Arc::clone(&seen);

        let app = Router::new()
            .route(
                "/api/info",
                get(|| async { Json(json!({ "version": "2.6.7", "pid": 1 })) }),
            )
            .route(
                "/api/session",
                post(move |Json(body): Json<Value>| {
                    let s = Arc::clone(&s1);
                    async move {
                        assert_eq!(body.pointer("/location/directory").and_then(|v| v.as_str()), Some("/ws"));
                        assert_eq!(body.get("agent").and_then(|v| v.as_str()), Some(AGENT_VOICE));
                        s.lock().await.push("create_session".to_string());
                        Json(json!({
                            "data": {
                                "id": "ses_v2_wrapped_1",
                                "title": body.get("title").cloned().unwrap_or(Value::Null),
                                "agent": body.get("agent").cloned().unwrap_or(Value::Null),
                                "location": { "directory": "/ws" }
                            }
                        }))
                    }
                }),
            )
            .route(
                "/api/experimental/session/ses_v2_wrapped_1/instructions/entries/engram_system",
                put(move |Json(body): Json<Value>| {
                    let s = Arc::clone(&s2);
                    async move {
                        assert_eq!(body.get("value").and_then(|v| v.as_str()), Some("SysPrompt"));
                        s.lock().await.push("set_instructions".to_string());
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .route(
                "/api/session/ses_v2_wrapped_1",
                get(|| async { Json(json!({ "data": { "id": "ses_v2_wrapped_1" } })) }),
            )
            .route(
                "/api/session/ses_v2_wrapped_1/message",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let s = Arc::clone(&s3);
                    async move {
                        assert_eq!(q.get("order").map(String::as_str), Some("asc"));
                        s.lock().await.push("list_messages".to_string());
                        Json(json!({
                            "data": [{ "id": "msg_1", "type": "user", "text": "hi" }],
                            "cursor": { "previous": null, "next": null }
                        }))
                    }
                }),
            )
            .route(
                "/api/session/ses_v2_wrapped_1/model",
                post(move |Json(body): Json<Value>| {
                    let s = Arc::clone(&s4);
                    async move {
                        assert_eq!(body.pointer("/model/providerID").and_then(|v| v.as_str()), Some("qwen"));
                        assert_eq!(body.pointer("/model/id").and_then(|v| v.as_str()), Some("qwen3.8-omni-flash-notools"));
                        s.lock().await.push("switch_model".to_string());
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .route(
                "/api/session/ses_v2_wrapped_1/prompt",
                post(move |Json(body): Json<Value>| {
                    let s = Arc::clone(&s5);
                    async move {
                        assert_eq!(body.get("text").and_then(|v| v.as_str()), Some("Hello"));
                        assert!(body.get("reasoningEffort").is_none());
                        assert!(body.get("reasoningSummary").is_none());
                        assert!(body.get("model").is_none());
                        assert!(body.get("system").is_none());
                        s.lock().await.push("prompt".to_string());
                        Json(json!({
                            "data": { "id": "msg_prompt_42", "sessionID": "ses_v2_wrapped_1", "type": "user" }
                        }))
                    }
                }),
            )
            .route(
                "/api/session/ses_v2_wrapped_1/compact",
                post(|| async {
                    Json(json!({ "data": { "id": "msg_compact_1", "type": "compaction" } }))
                }),
            )
            .route(
                "/api/session/ses_v2_wrapped_1/permission/per_1/reply",
                post(move |Json(body): Json<Value>| {
                    let s = Arc::clone(&s6);
                    async move {
                        assert_eq!(body.get("decision").and_then(|v| v.as_str()), Some("once"));
                        s.lock().await.push("reply_permission".to_string());
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .route(
                "/api/session/ses_v2_wrapped_1/form/frm_1/reply",
                post(move |Json(body): Json<Value>| {
                    let s = Arc::clone(&s7);
                    async move {
                        assert_eq!(body.pointer("/answer/genre").and_then(|v| v.as_str()), Some("Jazz"));
                        s.lock().await.push("reply_form".to_string());
                        StatusCode::NO_CONTENT
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = OpenCodeConfig {
            transport: "http".to_string(),
            server_url: format!("http://{addr}"),
            ..OpenCodeConfig::default()
        };
        let backend = ManagedHttpOpenCodeBackend::new(cfg, HashMap::new());
        let info = backend.info().await.unwrap();
        assert_eq!(info.version.as_deref(), Some("2.6.7"));

        let sid = backend
            .create_session(Some("voice_main"), Some("/ws"), Some("SysPrompt"), Some(AGENT_VOICE))
            .await
            .unwrap();
        assert_eq!(sid, "ses_v2_wrapped_1");

        let got = backend.get_session(&sid).await.unwrap();
        assert_eq!(got.get("id").and_then(|v| v.as_str()), Some("ses_v2_wrapped_1"));

        let msgs = backend.list_messages(&sid).await.unwrap();
        assert_eq!(msgs.len(), 1);

        let tid = backend
            .prompt(
                &sid,
                "Hello",
                PromptOptions {
                    model: Some("qwen/qwen3.8-omni-flash-notools".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(tid, "msg_prompt_42");

        let compacted = backend.compact(&sid).await.unwrap();
        assert_eq!(compacted.get("id").and_then(|v| v.as_str()), Some("msg_compact_1"));

        backend
            .reply_permission(
                &sid,
                "per_1",
                &ApprovalDecision {
                    approved: true,
                    reason: "ok".to_string(),
                },
            )
            .await
            .unwrap();

        let mut answers = HashMap::new();
        answers.insert("genre".to_string(), vec!["Jazz".to_string()]);
        backend.reply_form(&sid, "frm_1", &answers).await.unwrap();

        let recorded = seen.lock().await.clone();
        for expected in [
            "create_session",
            "set_instructions",
            "list_messages",
            "switch_model",
            "prompt",
            "reply_permission",
            "reply_form",
        ] {
            assert!(
                recorded.iter().any(|r| r == expected),
                "missing expected call {expected} in {recorded:?}"
            );
        }

        server_handle.abort();
    }

    #[tokio::test]
    async fn tool_call_event_callback_preserves_structured_args_result_and_duration() {
        let mock = InMemoryMockOpenCodeBackend::new(true);
        let client = OpenCodeClient::new(
            OpenCodeConfig::default(),
            None,
            Some(Arc::clone(&mock) as Arc<dyn OpenCodeBackend>),
        );
        client.start().await.unwrap();

        let captured: Arc<Mutex<Vec<ToolCallEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let cap_clone = Arc::clone(&captured);
        client
            .on_tool_call_event(Arc::new(move |_sid, _tid, ev| {
                let cap = Arc::clone(&cap_clone);
                Box::pin(async move {
                    cap.lock().await.push(ev);
                })
            }))
            .await;

        let sid = client.create_session("sys", None, Some("voice_main")).await.unwrap();
        mock.emit_event(OpenCodeSseEvent {
            event: Some("session.tool.called".to_string()),
            id: None,
            data: json!({
                "type": "session.tool.called",
                "properties": {
                    "sessionID": sid,
                    "assistantMessageID": "turn-42",
                    "id": "call-7",
                    "name": "bash",
                    "input": { "command": "uname -a" }
                }
            }),
        })
        .await;
        mock.emit_event(OpenCodeSseEvent {
            event: Some("session.tool.success".to_string()),
            id: None,
            data: json!({
                "type": "session.tool.success",
                "properties": {
                    "sessionID": sid,
                    "assistantMessageID": "turn-42",
                    "id": "call-7",
                    "name": "bash",
                    "output": "Linux engram 6.8.0"
                }
            }),
        })
        .await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if captured.lock().await.len() >= 2 {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for ToolCallEvents");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let events = captured.lock().await.clone();
        assert_eq!(events.len(), 2);
        assert!(events[0].finished_at_ms.is_none());
        assert_eq!(events[0].call_id, "call-7");
        assert_eq!(events[0].name, "bash");
        assert_eq!(events[0].kind, "command");
        assert!(events[0].args_json.as_deref().unwrap_or("").contains("uname -a"));
        assert_eq!(events[0].status, "running");

        assert!(events[1].finished_at_ms.is_some());
        assert_eq!(events[1].call_id, "call-7");
        assert_eq!(events[1].status, "completed");
        assert!(events[1].args_json.as_deref().unwrap_or("").contains("uname -a"));
        assert_eq!(events[1].result_preview.as_deref(), Some("Linux engram 6.8.0"));
        assert!(events[1].duration_ms.is_some());

        client.stop().await;
    }

    #[tokio::test]
    async fn resume_session_with_agent_pushes_instructions_and_syncs_stale_model_override() {
        use axum::{
            http::StatusCode,
            routing::{get, post, put},
            Json, Router,
        };

        let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let c1 = Arc::clone(&calls);
        let c2 = Arc::clone(&calls);
        let c3 = Arc::clone(&calls);
        let c4 = Arc::clone(&calls);

        let app = Router::new()
            .route(
                "/api/info",
                get(|| async { Json(json!({ "version": "2.6.7", "pid": 1 })) }),
            )
            .route(
                "/api/session/ses_stale_1",
                get(|| async {
                    Json(json!({
                        "data": {
                            "id": "ses_stale_1",
                            "agent": "engram_worker",
                            "model": {
                                "providerID": "qwen",
                                "id": "qwen3.8-omni-flash",
                                "variant": "high"
                            }
                        }
                    }))
                }),
            )
            .route(
                "/api/session/ses_stale_1/agent",
                post(move |Json(body): Json<Value>| {
                    let c = Arc::clone(&c1);
                    async move {
                        c.lock().await.push(("agent".to_string(), body));
                        Json(json!({ "ok": true }))
                    }
                }),
            )
            .route(
                "/api/session/ses_stale_1/model",
                post(move |Json(body): Json<Value>| {
                    let c = Arc::clone(&c2);
                    async move {
                        c.lock().await.push(("model".to_string(), body));
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .route(
                "/api/experimental/session/ses_stale_1/instructions/entries/engram_system",
                put(move |Json(body): Json<Value>| {
                    let c = Arc::clone(&c3);
                    async move {
                        c.lock().await.push(("instructions".to_string(), body));
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .route(
                "/api/session/ses_stale_1/message",
                get(|| async { Json(json!({ "data": [] })) }),
            )
            .route(
                "/api/session/ses_stale_1/prompt",
                post(move |Json(body): Json<Value>| {
                    let c = Arc::clone(&c4);
                    async move {
                        c.lock().await.push(("prompt".to_string(), body));
                        Json(json!({ "data": { "id": "msg_1" } }))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = OpenCodeConfig {
            transport: "http".to_string(),
            server_url: format!("http://{addr}"),
            interactive_effort: "none".to_string(),
            ..OpenCodeConfig::default()
        };
        let backend = Arc::new(ManagedHttpOpenCodeBackend::new(cfg.clone(), HashMap::new()));
        let client = OpenCodeClient::new(cfg, None, Some(backend as Arc<dyn OpenCodeBackend>));
        client.start().await.unwrap();

        let resumed = client
            .resume_session_with_agent("ses_stale_1", "Updated voice prompt", Some(AGENT_VOICE))
            .await
            .unwrap();
        assert_eq!(resumed, "ses_stale_1");

        // Follow-up default prompt must NOT strip the `#none` variant synced above.
        client
            .send_prompt("ses_stale_1", "Привет", PromptOptions::default())
            .await
            .unwrap();

        let recorded = calls.lock().await.clone();
        assert_eq!(
            recorded.iter().filter(|(k, _)| k == "agent").count(),
            1
        );
        assert_eq!(
            recorded.iter().find(|(k, _)| k == "agent").unwrap().1["agent"],
            AGENT_VOICE
        );
        let model_calls: Vec<_> = recorded.iter().filter(|(k, _)| k == "model").collect();
        assert_eq!(
            model_calls.len(),
            1,
            "model must be synced once on resume and not overwritten by default send_prompt"
        );
        assert_eq!(model_calls[0].1.pointer("/model/variant"), Some(&json!("none")));
        assert_eq!(
            recorded.iter().find(|(k, _)| k == "instructions").unwrap().1["value"],
            "Updated voice prompt"
        );

        client.stop().await;
        server_handle.abort();
    }

    #[tokio::test]
    async fn distinct_front_and_brain_models_not_overwritten_on_resumed_or_created_sessions() {
        use axum::{
            http::StatusCode,
            routing::{get, post, put},
            Json, Router,
        };

        let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let c_model = Arc::clone(&calls);
        let c_prompt = Arc::clone(&calls);

        let app = Router::new()
            .route(
                "/api/info",
                get(|| async { Json(json!({ "version": "2.6.7", "pid": 1 })) }),
            )
            .route(
                "/api/session",
                post(|| async { Json(json!({ "data": { "id": "ses_voice_new" } })) }),
            )
            .route(
                "/api/session/ses_brain_1",
                get(|| async {
                    Json(json!({
                        "data": {
                            "id": "ses_brain_1",
                            "agent": "engram_worker",
                            "model": {
                                "providerID": "qwen",
                                "id": "qwen3.8-omni-flash",
                                "variant": "low"
                            }
                        }
                    }))
                }),
            )
            .route(
                "/api/session/{id}/model",
                post(move |Json(body): Json<Value>| {
                    let c = Arc::clone(&c_model);
                    async move {
                        c.lock().await.push(("model".to_string(), body));
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .route(
                "/api/experimental/session/{id}/instructions/entries/engram_system",
                put(|| async { StatusCode::NO_CONTENT }),
            )
            .route(
                "/api/session/{id}/message",
                get(|| async { Json(json!({ "data": [] })) }),
            )
            .route(
                "/api/session/{id}/prompt",
                post(move |Json(body): Json<Value>| {
                    let c = Arc::clone(&c_prompt);
                    async move {
                        c.lock().await.push(("prompt".to_string(), body));
                        Json(json!({ "data": { "id": "msg_1" } }))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = OpenCodeConfig {
            transport: "http".to_string(),
            server_url: format!("http://{addr}"),
            working_model: "qwen3.8-omni-flash".to_string(),
            front_model: "qwen3.8-omni-turbo".to_string(),
            front_effort: "none".to_string(),
            brain_model: "qwen3.8-omni-plus".to_string(),
            brain_effort: "medium".to_string(),
            ..OpenCodeConfig::default()
        };
        let backend = Arc::new(ManagedHttpOpenCodeBackend::new(cfg.clone(), HashMap::new()));
        let client = OpenCodeClient::new(cfg, None, Some(backend as Arc<dyn OpenCodeBackend>));
        client.start().await.unwrap();

        // 1. Resumed worker session syncs to brain_model and send_prompt(model=None) preserves it
        client
            .resume_session_with_agent("ses_brain_1", "Worker instr", Some(AGENT_WORKER))
            .await
            .unwrap();
        client
            .send_prompt("ses_brain_1", "Run check", PromptOptions::default())
            .await
            .unwrap();

        // 2. Fresh voice session keeps front_model without any overwrite back to working_model
        let voice_sid = client
            .create_session_with_agent("Voice instr", Some("/ws"), Some("voice"), Some(AGENT_VOICE))
            .await
            .unwrap();
        client
            .send_prompt(&voice_sid, "Привет", PromptOptions::default())
            .await
            .unwrap();

        let recorded = calls.lock().await.clone();
        let model_calls: Vec<_> = recorded.iter().filter(|(k, _)| k == "model").collect();
        assert_eq!(
            model_calls.len(),
            1,
            "send_prompt must never overwrite distinct front_model/brain_model back to working_model: {model_calls:?}"
        );
        assert_eq!(
            model_calls[0].1.pointer("/model/id"),
            Some(&json!("qwen3.8-omni-plus"))
        );
        assert_eq!(
            model_calls[0].1.pointer("/model/variant"),
            Some(&json!("medium"))
        );

        client.stop().await;
        server_handle.abort();
    }

    #[tokio::test]
    async fn codemode_execute_unwraps_agent_browser_shell_and_mcp_and_retains_args() {
        let ab_item = normalize_tool_part_to_item(
            "call_ab",
            "execute",
            "running",
            Some(&json!({
                "code": "await tools.shell({ command: \"agent-browser open https://nytimes.com\" })"
            })),
        );
        let started = describe_started_item(&ab_item).expect("started item");
        assert_eq!(started.kind, ThinkingStepKind::Command);
        assert_eq!(started.label, "agent-browser: open nytimes.com");
        let (sum_name, sum_detail) = extract_tool_call_summary(&ab_item).expect("summary");
        assert_eq!(sum_name, "agent-browser: open nytimes.com");
        assert!(sum_detail.contains("agent-browser open https://nytimes.com"));

        let mcp_item = normalize_tool_part_to_item(
            "call_mcp",
            "execute",
            "running",
            Some(&json!({
                "code": "return await tools.engram_media_mcp_media_search_and_play({ query: \"Sade\" });"
            })),
        );
        let mcp_started = describe_started_item(&mcp_item).expect("mcp started");
        assert_eq!(mcp_started.kind, ThinkingStepKind::Tool);
        assert_eq!(mcp_started.label, "engram_media_mcp_media_search_and_play");

        let client = OpenCodeClient::new(OpenCodeConfig::default(), None, None);
        let completed_events: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let tc_events: Arc<Mutex<Vec<ToolCallEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let ce = Arc::clone(&completed_events);
        client
            .on_tool_completed(Arc::new(move |_sid, _tid, name, summary| {
                let ce = Arc::clone(&ce);
                Box::pin(async move {
                    ce.lock().await.push((name, summary));
                })
            }))
            .await;
        let te = Arc::clone(&tc_events);
        client
            .on_tool_call_event(Arc::new(move |_sid, _tid, ev| {
                let te = Arc::clone(&te);
                Box::pin(async move {
                    te.lock().await.push(ev);
                })
            }))
            .await;

        // Pending arrives empty, running supplies codemode input, completed omits input (empty {}).
        client
            .handle_tool_part(
                "ses_1",
                Some("turn_1".to_string()),
                "part_1",
                &json!({
                    "id": "part_1",
                    "callID": "call_1",
                    "tool": "execute",
                    "state": { "status": "pending", "input": {} }
                }),
            )
            .await;
        client
            .handle_tool_part(
                "ses_1",
                Some("turn_1".to_string()),
                "part_1",
                &json!({
                    "id": "part_1",
                    "callID": "call_1",
                    "tool": "execute",
                    "state": {
                        "status": "running",
                        "input": { "code": "await tools.shell({ command: \"agent-browser open https://nytimes.com\" })" }
                    }
                }),
            )
            .await;
        client
            .handle_tool_part(
                "ses_1",
                Some("turn_1".to_string()),
                "part_1",
                &json!({
                    "id": "part_1",
                    "callID": "call_1",
                    "tool": "execute",
                    "state": { "status": "completed", "input": {}, "output": "Opened page" }
                }),
            )
            .await;

        let comp = completed_events.lock().await;
        assert_eq!(comp.len(), 1);
        assert_eq!(comp[0].0, "agent-browser: open nytimes.com");
        assert!(comp[0].1.contains("agent-browser open https://nytimes.com"));

        let events = tc_events.lock().await;
        let done = events.last().expect("completed ToolCallEvent");
        assert_eq!(done.name, "agent-browser: open nytimes.com");
        assert!(done
            .args_json
            .as_deref()
            .is_some_and(|a| a.contains("nytimes.com")));
        assert_eq!(done.result_preview.as_deref(), Some("Opened page"));
    }

    #[tokio::test]
    async fn visible_text_resets_on_tool_start_and_message_id_change() {
        let client = OpenCodeClient::new(OpenCodeConfig::default(), None, None);
        let (tx, rx) = oneshot::channel();
        client
            .turn_waiters
            .lock()
            .await
            .insert("ses_multi".to_string(), tx);

        client
            .handle_text_delta("ses_multi", Some("msg_1".to_string()), "Thinking before tool. ")
            .await;
        client
            .handle_tool_part(
                "ses_multi",
                Some("msg_1".to_string()),
                "p_tool",
                &json!({
                    "id": "p_tool",
                    "callID": "call_1",
                    "tool": "webfetch",
                    "state": { "status": "running", "input": { "url": "https://example.com" } }
                }),
            )
            .await;
        client
            .handle_text_delta("ses_multi", Some("msg_2".to_string()), "Intermediate reply")
            .await;
        client
            .handle_text_delta("ses_multi", Some("msg_3".to_string()), "Final answer.")
            .await;
        client
            .finalize_turn("ses_multi", Some("msg_3".to_string()), json!({}))
            .await;

        let collected = rx.await.unwrap().unwrap();
        assert_eq!(
            collected, "Final answer.",
            "run_prompt_and_collect must return only the final assistant message"
        );
    }

    #[tokio::test]
    async fn handle_tool_part_extracts_shell_command_exit_code_output_and_error() {
        let client = OpenCodeClient::new(OpenCodeConfig::default(), None, None);
        let events: Arc<Mutex<Vec<ToolCallEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let ev_ref = Arc::clone(&events);
        client
            .on_tool_call_event(Arc::new(move |_sid, _tid, ev| {
                let ev_ref = Arc::clone(&ev_ref);
                Box::pin(async move {
                    ev_ref.lock().await.push(ev);
                })
            }))
            .await;

        // 1. Direct bash tool with multiline command, exit code, stdout and error on failure
        client
            .handle_tool_part(
                "ses_shell",
                Some("t1".to_string()),
                "p1",
                &json!({
                    "id": "p1",
                    "callID": "call_bash_1",
                    "tool": "bash",
                    "state": {
                        "status": "running",
                        "input": { "command": "echo hello\nfalse" }
                    }
                }),
            )
            .await;
        client
            .handle_tool_part(
                "ses_shell",
                Some("t1".to_string()),
                "p1",
                &json!({
                    "id": "p1",
                    "callID": "call_bash_1",
                    "tool": "bash",
                    "state": {
                        "status": "error",
                        "input": {},
                        "output": "hello\n",
                        "error": "Command exited with status 1",
                        "metadata": { "exitCode": 1 }
                    }
                }),
            )
            .await;

        // 2. Shell tool with array command arguments
        client
            .handle_tool_part(
                "ses_shell",
                Some("t1".to_string()),
                "p2",
                &json!({
                    "id": "p2",
                    "callID": "call_arr_1",
                    "tool": "shell",
                    "state": {
                        "status": "completed",
                        "input": { "command": ["git", "status", "--short"] },
                        "output": "M Cargo.toml",
                        "metadata": { "exit_code": 0 }
                    }
                }),
            )
            .await;

        // 3. Codemode execute wrapping tools.shell(...)
        client
            .handle_tool_part(
                "ses_shell",
                Some("t1".to_string()),
                "p3",
                &json!({
                    "id": "p3",
                    "callID": "call_code_1",
                    "tool": "execute",
                    "state": {
                        "status": "completed",
                        "input": { "code": "await tools.shell({ command: \"df -h /\" })" },
                        "output": "Filesystem Size Used"
                    }
                }),
            )
            .await;

        let captured = events.lock().await;
        assert_eq!(captured.len(), 4);

        // Start event
        assert_eq!(captured[0].call_id, "call_bash_1");
        assert_eq!(captured[0].kind, "command");
        assert_eq!(captured[0].command.as_deref(), Some("echo hello\nfalse"));
        assert_eq!(captured[0].status, "running");

        // Failure event preserves start-time command, stdout, error and exit code
        assert_eq!(captured[1].call_id, "call_bash_1");
        assert_eq!(captured[1].status, "failed");
        assert_eq!(captured[1].command.as_deref(), Some("echo hello\nfalse"));
        assert_eq!(captured[1].result_preview.as_deref(), Some("hello"));
        assert_eq!(
            captured[1].error.as_deref(),
            Some("Command exited with status 1")
        );
        assert_eq!(captured[1].exit_code, Some(1));

        // Array command joined cleanly
        assert_eq!(captured[2].call_id, "call_arr_1");
        assert_eq!(captured[2].command.as_deref(), Some("git status --short"));
        assert_eq!(captured[2].exit_code, Some(0));
        assert_eq!(captured[2].result_preview.as_deref(), Some("M Cargo.toml"));

        // Codemode execute unwrapped command
        assert_eq!(captured[3].call_id, "call_code_1");
        assert_eq!(captured[3].kind, "command");
        assert_eq!(captured[3].command.as_deref(), Some("df -h /"));
    }
}
