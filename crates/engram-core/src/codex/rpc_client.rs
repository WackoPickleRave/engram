use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{broadcast, oneshot, Mutex};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{info, warn};

use crate::config::CodexConfig;
use crate::state::{ChoiceOption, StateStore, ThinkingStepKind, TranscriptChoices, UserInputQuestion};

#[derive(Debug, Clone, thiserror::Error)]
#[error("Codex RPC error {code}: {message}")]
pub struct CodexRpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct CodexApprovalRequest {
    pub request_id: Value,
    pub thread_id: String,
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
    pub fn rpc_value(&self) -> &'static str {
        if self.approved {
            "accept"
        } else {
            "decline"
        }
    }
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
pub type ThreadCompactedCallback =
    Arc<dyn Fn(String, Option<String>) -> BoxFuture<()> + Send + Sync>;
pub type DisconnectedCallback = Arc<dyn Fn(String) -> BoxFuture<()> + Send + Sync>;
#[derive(Debug, Clone)]
pub struct CodexUserInputRequest {
    pub request_id: Value,
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub questions: Vec<UserInputQuestion>,
    pub raw_params: Value,
}

pub type UserInputCallback =
    Arc<dyn Fn(CodexUserInputRequest) -> BoxFuture<HashMap<String, Vec<String>>> + Send + Sync>;

pub type ApprovalCallback =
    Arc<dyn Fn(CodexApprovalRequest) -> BoxFuture<ApprovalDecision> + Send + Sync>;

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

#[derive(Debug, Clone)]
pub struct RealtimeStartParams {
    pub thread_id: String,
    pub sdp: String,
    pub prompt: Option<String>,
}

#[derive(Debug, Clone)]
pub enum RealtimeNotification {
    Started {
        thread_id: String,
        version: String,
        realtime_session_id: Option<String>,
    },
    Sdp {
        thread_id: String,
        sdp: String,
    },
    TranscriptDelta {
        thread_id: String,
        role: String,
        delta: String,
    },
    TranscriptDone {
        thread_id: String,
        role: String,
        text: String,
    },
    ItemTranscriptDelta {
        thread_id: String,
        item_id: String,
        delta: String,
    },
    ItemStarted {
        thread_id: String,
        item: Value,
    },
    ItemCompleted {
        thread_id: String,
        item: Value,
    },
    ItemAdded {
        thread_id: String,
        item: Value,
    },
    Error {
        thread_id: String,
        message: String,
    },
    Closed {
        thread_id: String,
        reason: Option<String>,
    },
}

impl RealtimeNotification {
    pub fn thread_id(&self) -> &str {
        match self {
            Self::Started { thread_id, .. }
            | Self::Sdp { thread_id, .. }
            | Self::TranscriptDelta { thread_id, .. }
            | Self::TranscriptDone { thread_id, .. }
            | Self::ItemTranscriptDelta { thread_id, .. }
            | Self::ItemStarted { thread_id, .. }
            | Self::ItemCompleted { thread_id, .. }
            | Self::ItemAdded { thread_id, .. }
            | Self::Error { thread_id, .. }
            | Self::Closed { thread_id, .. } => thread_id,
        }
    }
}

#[async_trait]
pub trait CodexTransport: Send + Sync + 'static {
    async fn start(&self) -> Result<()>;
    async fn send(&self, payload: Value) -> Result<()>;
    async fn receive(&self) -> Result<Option<Value>>;
    async fn close(&self) -> Result<()>;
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

pub struct StdioCodexTransport {
    command: Vec<String>,
    cwd: PathBuf,
    codex_home: PathBuf,
    extra_env: HashMap<String, String>,
    stdin: Mutex<Option<ChildStdin>>,
    stdout: Mutex<Option<BufReader<ChildStdout>>>,
    child: Mutex<Option<Child>>,
    stderr_task: Mutex<Option<JoinHandle<()>>>,
}

impl StdioCodexTransport {
    pub fn new(
        command: Vec<String>,
        cwd: PathBuf,
        codex_home: PathBuf,
        extra_env: HashMap<String, String>,
    ) -> Self {
        Self {
            command,
            cwd,
            codex_home,
            extra_env,
            stdin: Mutex::new(None),
            stdout: Mutex::new(None),
            child: Mutex::new(None),
            stderr_task: Mutex::new(None),
        }
    }
}

#[async_trait]
impl CodexTransport for StdioCodexTransport {
    async fn start(&self) -> Result<()> {
        if self.command.is_empty() {
            return Err(anyhow!("Empty codex command"));
        }
        std::fs::create_dir_all(&self.cwd)?;
        std::fs::create_dir_all(&self.codex_home)?;

        info!(
            "Starting Codex App Server via stdio: cmd={:?} cwd={} CODEX_HOME={}",
            self.command,
            self.cwd.display(),
            self.codex_home.display()
        );
        let mut cmd = Command::new(&self.command[0]);
        cmd.args(&self.command[1..])
            .current_dir(&self.cwd)
            .env("CODEX_HOME", &self.codex_home)
            .envs(&self.extra_env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("failed to open codex stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("failed to open codex stdout"))?;
        let stderr = child.stderr.take();

        *self.stdin.lock().await = Some(stdin);
        *self.stdout.lock().await = Some(BufReader::new(stdout));
        *self.child.lock().await = Some(child);

        if let Some(err_stream) = stderr {
            let task = tokio::spawn(async move {
                let mut reader = BufReader::new(err_stream);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    let trimmed = line.trim_end();
                    if !trimmed.is_empty() {
                        info!("[codex-app-server stderr] {trimmed}");
                    }
                    line.clear();
                }
            });
            *self.stderr_task.lock().await = Some(task);
        }
        Ok(())
    }

    async fn send(&self, payload: Value) -> Result<()> {
        let mut guard = self.stdin.lock().await;
        let stdin = guard
            .as_mut()
            .ok_or_else(|| anyhow!("Codex stdio transport is not started"))?;
        let mut raw = serde_json::to_string(&payload)?;
        raw.push('\n');
        stdin.write_all(raw.as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }

    async fn receive(&self) -> Result<Option<Value>> {
        let mut guard = self.stdout.lock().await;
        let Some(reader) = guard.as_mut() else {
            return Ok(None);
        };
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).await?;
            if n == 0 {
                return Ok(None);
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(trimmed) {
                Ok(v) => return Ok(Some(v)),
                Err(_) => {
                    warn!(
                        "Ignoring non-JSON line on codex stdout: {}",
                        &trimmed[..trimmed.len().min(160)]
                    );
                }
            }
        }
    }

    async fn close(&self) -> Result<()> {
        *self.stdin.lock().await = None;
        *self.stdout.lock().await = None;
        if let Some(mut child) = self.child.lock().await.take() {
            terminate_child(&mut child, Duration::from_secs(5)).await;
        }
        if let Some(task) = self.stderr_task.lock().await.take() {
            task.abort();
            let _ = task.await;
        }
        Ok(())
    }
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub struct WebSocketCodexTransport {
    url: String,
    bearer_token: String,
    write_half: Mutex<Option<futures_util::stream::SplitSink<WsStream, WsMessage>>>,
    read_half: Mutex<Option<futures_util::stream::SplitStream<WsStream>>>,
}

impl WebSocketCodexTransport {
    pub fn new(url: String, bearer_token: String) -> Self {
        Self {
            url,
            bearer_token,
            write_half: Mutex::new(None),
            read_half: Mutex::new(None),
        }
    }
}

#[async_trait]
impl CodexTransport for WebSocketCodexTransport {
    async fn start(&self) -> Result<()> {
        let mut req = self.url.clone().into_client_request()?;
        if !self.bearer_token.trim().is_empty() {
            let val = HeaderValue::from_str(&format!("Bearer {}", self.bearer_token.trim()))?;
            req.headers_mut().insert("Authorization", val);
        }
        let (ws, _) = tokio_tungstenite::connect_async(req).await?;
        let (sink, stream) = ws.split();
        *self.write_half.lock().await = Some(sink);
        *self.read_half.lock().await = Some(stream);
        Ok(())
    }

    async fn send(&self, payload: Value) -> Result<()> {
        let mut guard = self.write_half.lock().await;
        let sink = guard
            .as_mut()
            .ok_or_else(|| anyhow!("Codex WebSocket transport is not connected"))?;
        let text = serde_json::to_string(&payload)?;
        sink.send(WsMessage::Text(text.into())).await?;
        Ok(())
    }

    async fn receive(&self) -> Result<Option<Value>> {
        let mut guard = self.read_half.lock().await;
        let Some(stream) = guard.as_mut() else {
            return Ok(None);
        };
        while let Some(item) = stream.next().await {
            match item {
                Ok(WsMessage::Text(txt)) => match serde_json::from_str::<Value>(txt.as_str()) {
                    Ok(v) => return Ok(Some(v)),
                    Err(_) => warn!("Ignoring invalid JSON from Codex WS"),
                },
                Ok(WsMessage::Close(_)) => return Ok(None),
                Ok(_) => continue,
                Err(_) => return Ok(None),
            }
        }
        Ok(None)
    }

    async fn close(&self) -> Result<()> {
        if let Some(mut sink) = self.write_half.lock().await.take() {
            let _ = sink.close().await;
        }
        *self.read_half.lock().await = None;
        Ok(())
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

type PendingRpcMap = HashMap<u64, oneshot::Sender<Result<Value, CodexRpcError>>>;

struct ApprovalConfig {
    callback: ApprovalCallback,
    inner_timeout_sec: Option<f64>,
}

pub struct CodexRpcClient {
    config: CodexConfig,
    state: Option<StateStore>,
    transport: Mutex<Option<Arc<dyn CodexTransport>>>,
    owns_transport: bool,
    lifecycle_lock: Mutex<()>,
    next_id: AtomicU64,
    pending: Arc<Mutex<PendingRpcMap>>,
    reader_task: Mutex<Option<JoinHandle<()>>>,
    started: Arc<AtomicBool>,
    authenticated: Arc<AtomicBool>,
    account_info: Arc<std::sync::RwLock<String>>,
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
    thread_compacted_callbacks: Arc<Mutex<Vec<ThreadCompactedCallback>>>,
    disconnect_callbacks: Arc<Mutex<Vec<DisconnectedCallback>>>,
    approval_handler: Arc<Mutex<Option<ApprovalConfig>>>,
    user_input_handler: Arc<Mutex<Option<UserInputCallback>>>,
    tool_timers: Arc<Mutex<HashMap<String, JoinHandle<()>>>>,
    realtime_tx: broadcast::Sender<RealtimeNotification>,
    extra_env: std::sync::RwLock<HashMap<String, String>>,
}

impl CodexRpcClient {
    pub fn new(
        config: CodexConfig,
        state: Option<StateStore>,
        transport: Option<Arc<dyn CodexTransport>>,
    ) -> Arc<Self> {
        let owns_transport = transport.is_none();
        let (realtime_tx, _) = broadcast::channel(256);
        Arc::new(Self {
            config,
            state,
            transport: Mutex::new(transport),
            owns_transport,
            lifecycle_lock: Mutex::new(()),
            next_id: AtomicU64::new(1),
            pending: Arc::new(Mutex::new(HashMap::new())),
            reader_task: Mutex::new(None),
            started: Arc::new(AtomicBool::new(false)),
            authenticated: Arc::new(AtomicBool::new(false)),
            account_info: Arc::new(std::sync::RwLock::new(String::new())),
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
            thread_compacted_callbacks: Arc::new(Mutex::new(Vec::new())),
            disconnect_callbacks: Arc::new(Mutex::new(Vec::new())),
            approval_handler: Arc::new(Mutex::new(None)),
            user_input_handler: Arc::new(Mutex::new(None)),
            tool_timers: Arc::new(Mutex::new(HashMap::new())),
            realtime_tx,
            extra_env: std::sync::RwLock::new(HashMap::new()),
        })
    }

    pub fn set_extra_env(&self, env: HashMap<String, String>) {
        *self.extra_env.write().unwrap() = env;
    }

    pub fn subscribe_realtime(&self) -> broadcast::Receiver<RealtimeNotification> {
        self.realtime_tx.subscribe()
    }

    pub fn is_connected(&self) -> bool {
        self.started.load(Ordering::SeqCst)
    }

    pub fn is_authenticated(&self) -> bool {
        self.authenticated.load(Ordering::SeqCst)
    }

    pub fn config(&self) -> &CodexConfig {
        &self.config
    }

    pub fn is_mock_mode(&self) -> bool {
        self.config.mock_mode
    }

    pub fn account_info(&self) -> String {
        self.account_info.read().unwrap().clone()
    }

    pub fn format_account_info(account: &Value) -> String {
        let nested = account.get("account").and_then(|v| v.as_object());
        let plan = account
            .get("planType")
            .and_then(|v| v.as_str())
            .or_else(|| nested.and_then(|m| m.get("planType")).and_then(|v| v.as_str()))
            .unwrap_or("")
            .trim();
        let auth_type = account
            .get("authMode")
            .and_then(|v| v.as_str())
            .or_else(|| nested.and_then(|m| m.get("type")).and_then(|v| v.as_str()))
            .or_else(|| account.get("type").and_then(|v| v.as_str()))
            .unwrap_or("")
            .trim();
        let mut parts = Vec::new();
        if !auth_type.is_empty() {
            if auth_type.eq_ignore_ascii_case("chatgpt") {
                parts.push("ChatGPT".to_string());
            } else {
                parts.push(auth_type.to_string());
            }
        }
        if !plan.is_empty() {
            parts.push(format!("план {plan}"));
        }
        if parts.is_empty() {
            "Подписка ChatGPT".to_string()
        } else {
            parts.join(" · ")
        }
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

    pub async fn on_thread_compacted(&self, cb: ThreadCompactedCallback) {
        self.thread_compacted_callbacks.lock().await.push(cb);
    }

    pub async fn on_disconnected(&self, cb: DisconnectedCallback) {
        self.disconnect_callbacks.lock().await.push(cb);
    }

    async fn notify_disconnected(&self, reason: &str) {
        let cbs = self.disconnect_callbacks.lock().await.clone();
        for cb in cbs {
            cb(reason.to_string()).await;
        }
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

    fn build_default_transport(&self) -> Arc<dyn CodexTransport> {
        if self.config.transport == "ws" && !self.config.ws_url.trim().is_empty() {
            Arc::new(WebSocketCodexTransport::new(
                self.config.ws_url.clone(),
                self.config.ws_bearer_token.expose().to_string(),
            ))
        } else {
            let extra_env = self.extra_env.read().unwrap().clone();
            Arc::new(StdioCodexTransport::new(
                vec![
                    self.config.bin_path.clone(),
                    "app-server".to_string(),
                    "--listen".to_string(),
                    "stdio://".to_string(),
                ],
                self.config.workdir.clone(),
                self.config.codex_home.clone(),
                extra_env,
            ))
        }
    }

    pub async fn start(self: &Arc<Self>) -> Result<bool> {
        if let Some(st) = &self.state {
            st.set_codex_transport(&self.config.transport);
        }

        let has_injected_transport = self.transport.lock().await.is_some();
        if self.config.mock_mode && !has_injected_transport {
            self.started.store(true, Ordering::SeqCst);
            self.authenticated.store(true, Ordering::SeqCst);
            *self.account_info.write().unwrap() = "Mock · ChatGPT".to_string();
            if let Some(st) = &self.state {
                st.set_codex_state(true, true, "mock", "Mock · ChatGPT");
                st.set_service_health(
                    "codex-app-server",
                    "mock",
                    "Running in ENGRAM_CODEX_MOCK mode",
                );
            }
            return Ok(true);
        }

        let transport = {
            let mut guard = self.transport.lock().await;
            if let Some(t) = guard.as_ref() {
                Arc::clone(t)
            } else {
                if self.config.transport == "stdio"
                    && find_binary_in_path(&self.config.bin_path).is_none()
                {
                    let msg = format!(
                        "Codex binary '{}' not found on PATH; running degraded without Codex App Server.",
                        self.config.bin_path
                    );
                    warn!("{msg}");
                    *self.account_info.write().unwrap() = String::new();
                    if let Some(st) = &self.state {
                        st.set_codex_state(false, false, "missing_binary", "");
                        st.set_service_health("codex-app-server", "offline", msg);
                    }
                    return Ok(false);
                }
                let built = self.build_default_transport();
                *guard = Some(Arc::clone(&built));
                built
            }
        };

        transport.start().await?;
        self.started.store(true, Ordering::SeqCst);

        let reader_this = Arc::clone(self);
        let reader_transport = Arc::clone(&transport);
        *self.reader_task.lock().await = Some(tokio::spawn(async move {
            reader_this.read_loop(reader_transport).await;
        }));

        let required_human_approval = !self.is_never_approval();
        let init_res = async {
            self.request(
                "initialize",
                Some(json!({
                    "clientInfo": { "name": "engram-core", "version": "0.1.0" },
                    "capabilities": {
                        "experimentalApi": true,
                        "requiredHumanApproval": required_human_approval,
                    },
                })),
                Duration::from_secs(30),
            )
            .await?;
            self.notify("initialized", Some(json!({}))).await?;
            Ok::<(), anyhow::Error>(())
        }
        .await;

        if let Err(err) = init_res {
            self.stop().await;
            return Err(err);
        }

        let account = self.read_account().await;
        let authed = account
            .get("authenticated")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            || account.get("account").is_some_and(|v| !v.is_null())
            || account
                .get("planType")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty())
            || account
                .get("email")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty());

        self.authenticated.store(authed, Ordering::SeqCst);
        let acct_info = if authed {
            Self::format_account_info(&account)
        } else {
            String::new()
        };
        *self.account_info.write().unwrap() = acct_info.clone();

        if !authed {
            warn!(
                "Codex App Server is not authenticated. Sign in via Dashboard or run \
                 'docker compose exec engram-core codex login --device-auth'."
            );
        }

        if let Some(st) = &self.state {
            st.set_codex_state(
                true,
                authed,
                if authed { "ready" } else { "unauthenticated" },
                acct_info,
            );
            st.set_service_health(
                "codex-app-server",
                if authed { "ok" } else { "degraded" },
                if authed {
                    format!("Connected ({}), subscription active", self.config.transport)
                } else {
                    "Connected, awaiting `codex login --device-auth`".to_string()
                },
            );
        }
        Ok(true)
    }

    pub async fn reconnect(self: &Arc<Self>) -> Result<bool> {
        let _guard = self.lifecycle_lock.lock().await;
        self.stop().await;
        if self.owns_transport {
            *self.transport.lock().await = None;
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
        if let Some(mut h) = self.reader_task.lock().await.take() {
            if was_started {
                h.abort();
                let _ = h.await;
            } else if tokio::time::timeout(Duration::from_secs(2), &mut h)
                .await
                .is_err()
            {
                h.abort();
            }
        }
        {
            let mut pend = self.pending.lock().await;
            for (_, tx) in pend.drain() {
                let _ = tx.send(Err(CodexRpcError {
                    code: -32000,
                    message: "CodexRpcClient stopped".to_string(),
                    data: None,
                }));
            }
        }
        if let Some(t) = self.transport.lock().await.as_ref() {
            let _ = t.close().await;
        }
        if let Some(st) = &self.state {
            st.set_codex_state(false, self.is_authenticated(), "stopped", self.account_info());
            st.set_service_health("codex-app-server", "offline", "Stopped");
        }
        if was_started {
            self.notify_disconnected("CodexRpcClient stopped").await;
        }
    }

    pub async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value> {
        let transport_opt = self.transport.lock().await.clone();
        if self.config.mock_mode && transport_opt.is_none() {
            return Ok(self.mock_response(method));
        }
        let transport = transport_opt
            .filter(|_| self.is_connected())
            .ok_or_else(|| anyhow!("CodexRpcClient is not connected"))?;

        let req_id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(req_id, tx);

        let mut payload = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
        });
        if let Some(p) = params {
            payload["params"] = p;
        }

        if let Err(err) = transport.send(payload).await {
            self.pending.lock().await.remove(&req_id);
            return Err(err);
        }

        let res = tokio::time::timeout(timeout, rx).await;
        self.pending.lock().await.remove(&req_id);
        match res {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(rpc_err))) => Err(rpc_err.into()),
            Ok(Err(_)) => Err(anyhow!("Codex RPC channel closed")),
            Err(_) => Err(anyhow!("Codex RPC request '{method}' timed out")),
        }
    }

    pub async fn notify(&self, method: &str, params: Option<Value>) -> Result<()> {
        let transport_opt = self.transport.lock().await.clone();
        if self.config.mock_mode && transport_opt.is_none() {
            return Ok(());
        }
        let transport = transport_opt
            .filter(|_| self.is_connected())
            .ok_or_else(|| anyhow!("CodexRpcClient is not connected"))?;
        let mut payload = json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if let Some(p) = params {
            payload["params"] = p;
        }
        transport.send(payload).await
    }

    pub async fn list_skills(&self, force_reload: bool) -> Result<Value> {
        let params = json!({
            "forceReload": force_reload,
            "cwds": [self.config.workdir.to_string_lossy().to_string()],
        });
        self.request("skills/list", Some(params), Duration::from_secs(15))
            .await
    }

    pub async fn read_account(&self) -> Value {
        match self
            .request("account/read", Some(json!({})), Duration::from_secs(15))
            .await
        {
            Ok(v) if v.is_object() => v,
            Ok(_) => json!({}),
            Err(err) => {
                warn!("account/read returned error: {err}");
                json!({})
            }
        }
    }

    pub async fn realtime_start(&self, params: RealtimeStartParams) -> Result<Value> {
        let mut payload = json!({
            "threadId": params.thread_id,
            "version": "v3",
            "outputModality": "audio",
            "transport": {
                "type": "webrtc",
                "sdp": params.sdp,
            }
        });
        if let Some(prompt) = params.prompt.filter(|p| !p.trim().is_empty()) {
            payload["prompt"] = Value::String(prompt);
        }
        self.request("thread/realtime/start", Some(payload), Duration::from_secs(20))
            .await
    }

    pub async fn realtime_stop(&self, thread_id: &str) -> Result<Value> {
        self.request(
            "thread/realtime/stop",
            Some(json!({ "threadId": thread_id })),
            Duration::from_secs(10),
        )
        .await
    }

    pub async fn realtime_list_voices(&self) -> Result<Value> {
        self.request("thread/realtime/listVoices", Some(json!({})), Duration::from_secs(10))
            .await
    }

    fn build_thread_config(&self, effort: Option<&str>, reasoning_summary: Option<&str>) -> Value {
        let eff = effort
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.config.interactive_effort.trim());
        let sum = reasoning_summary
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.config.reasoning_summary.trim());
        let mut cfg = serde_json::Map::new();
        if !eff.is_empty() {
            cfg.insert(
                "model_reasoning_effort".to_string(),
                Value::String(eff.to_string()),
            );
        }
        if !sum.is_empty() {
            cfg.insert(
                "model_reasoning_summary".to_string(),
                Value::String(sum.to_string()),
            );
        }
        Value::Object(cfg)
    }

    pub async fn start_thread(
        &self,
        instructions: &str,
        cwd: Option<&str>,
        metadata: Option<Value>,
    ) -> Result<String> {
        self.start_thread_with_options(instructions, cwd, metadata, None, None)
            .await
    }

    pub async fn start_thread_with_options(
        &self,
        instructions: &str,
        cwd: Option<&str>,
        _metadata: Option<Value>,
        model: Option<&str>,
        service_tier: Option<&str>,
    ) -> Result<String> {
        let cwd_str = cwd
            .map(ToString::to_string)
            .unwrap_or_else(|| self.config.workdir.to_string_lossy().to_string());
        let mut params = json!({
            "cwd": cwd_str,
            "approvalPolicy": self.config.approval_policy,
            "sandbox": self.config.sandbox_mode,
        });
        if !instructions.is_empty() {
            params["developerInstructions"] = Value::String(instructions.to_string());
        }
        if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
            params["model"] = Value::String(m.to_string());
        }
        if let Some(tier) = service_tier.map(str::trim).filter(|s| !s.is_empty()) {
            params["serviceTier"] = Value::String(tier.to_string());
        }
        let thread_cfg = self.build_thread_config(None, None);
        if thread_cfg.as_object().is_some_and(|m| !m.is_empty()) {
            params["config"] = thread_cfg;
        }
        let res = self
            .request("thread/start", Some(params), Duration::from_secs(30))
            .await?;
        if let Some(id) = res
            .get("thread")
            .and_then(|t| t.get("id"))
            .and_then(|v| v.as_str())
            .or_else(|| res.get("threadId").and_then(|v| v.as_str()))
            .or_else(|| res.get("id").and_then(|v| v.as_str()))
        {
            return Ok(id.to_string());
        }
        Err(anyhow!("Unexpected thread/start response: {res}"))
    }

    pub async fn resume_thread(&self, thread_id: &str) -> Result<String> {
        self.resume_thread_with_instructions(thread_id, "").await
    }

    pub async fn resume_thread_with_instructions(
        &self,
        thread_id: &str,
        instructions: &str,
    ) -> Result<String> {
        self.resume_thread_with_options(thread_id, instructions, None, None, None, None, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn resume_thread_with_options(
        &self,
        thread_id: &str,
        instructions: &str,
        cwd: Option<&str>,
        model: Option<&str>,
        service_tier: Option<&str>,
        effort: Option<&str>,
        reasoning_summary: Option<&str>,
    ) -> Result<String> {
        let cwd_str = cwd
            .map(ToString::to_string)
            .unwrap_or_else(|| self.config.workdir.to_string_lossy().to_string());
        let mut params = json!({
            "threadId": thread_id,
            "cwd": cwd_str,
            "approvalPolicy": self.config.approval_policy,
            "sandbox": self.config.sandbox_mode,
            "excludeTurns": true,
        });
        if !instructions.is_empty() {
            params["developerInstructions"] = Value::String(instructions.to_string());
        }
        if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
            params["model"] = Value::String(m.to_string());
        }
        if let Some(tier) = service_tier.map(str::trim).filter(|s| !s.is_empty()) {
            params["serviceTier"] = Value::String(tier.to_string());
        }
        let thread_cfg = self.build_thread_config(effort, reasoning_summary);
        if thread_cfg.as_object().is_some_and(|m| !m.is_empty()) {
            params["config"] = thread_cfg;
        }
        let res = self
            .request("thread/resume", Some(params), Duration::from_secs(30))
            .await?;
        if let Some(id) = res
            .get("thread")
            .and_then(|t| t.get("id"))
            .and_then(|v| v.as_str())
        {
            return Ok(id.to_string());
        }
        Ok(thread_id.to_string())
    }

    pub async fn compact_thread(&self, thread_id: &str) -> Result<Value> {
        self.request(
            "thread/compact/start",
            Some(json!({ "threadId": thread_id })),
            Duration::from_secs(60),
        )
        .await
    }

    pub async fn start_turn(
        &self,
        thread_id: &str,
        user_text: &str,
        effort: Option<&str>,
    ) -> Result<String> {
        self.start_turn_with_options(thread_id, user_text, effort, None, None)
            .await
    }

    pub async fn start_turn_with_options(
        &self,
        thread_id: &str,
        user_text: &str,
        effort: Option<&str>,
        model: Option<&str>,
        service_tier: Option<&str>,
    ) -> Result<String> {
        self.start_turn_with_summary(thread_id, user_text, effort, model, service_tier, None)
            .await
    }

    pub async fn start_turn_with_summary(
        &self,
        thread_id: &str,
        user_text: &str,
        effort: Option<&str>,
        model: Option<&str>,
        service_tier: Option<&str>,
        summary: Option<&str>,
    ) -> Result<String> {
        let eff = effort
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.config.interactive_effort);
        let sum = summary
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.config.reasoning_summary);
        let mut params = json!({
            "threadId": thread_id,
            "input": [{ "type": "text", "text": user_text }],
            "effort": eff,
            "summary": sum,
        });
        if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
            params["model"] = Value::String(m.to_string());
        }
        if let Some(tier) = service_tier.map(str::trim).filter(|s| !s.is_empty()) {
            params["serviceTier"] = Value::String(tier.to_string());
        }
        let res = self
            .request("turn/start", Some(params), Duration::from_secs(30))
            .await?;
        if let Some(id) = res
            .get("turn")
            .and_then(|t| t.get("id"))
            .and_then(|v| v.as_str())
            .or_else(|| res.get("turnId").and_then(|v| v.as_str()))
            .or_else(|| res.get("id").and_then(|v| v.as_str()))
        {
            return Ok(id.to_string());
        }
        let seq = self.next_id.fetch_add(1, Ordering::SeqCst);
        Ok(format!("turn-{seq}"))
    }

    pub async fn steer_turn(
        &self,
        thread_id: &str,
        instruction: &str,
        turn_id: Option<&str>,
    ) -> Result<Value> {
        let mut params = json!({
            "threadId": thread_id,
            "input": [{ "type": "text", "text": instruction }],
        });
        if let Some(tid) = turn_id {
            params["turnId"] = Value::String(tid.to_string());
        }
        self.request("turn/steer", Some(params), Duration::from_secs(30))
            .await
    }

    pub async fn interrupt_turn(
        &self,
        thread_id: &str,
        turn_id: Option<&str>,
    ) -> Result<Value> {
        let mut params = json!({ "threadId": thread_id });
        if let Some(tid) = turn_id {
            params["turnId"] = Value::String(tid.to_string());
        }
        self.request("turn/interrupt", Some(params), Duration::from_secs(30))
            .await
    }

    async fn read_loop(self: Arc<Self>, transport: Arc<dyn CodexTransport>) {
        let mut disconnect_reason: Option<String> = None;
        while self.is_connected() {
            match transport.receive().await {
                Ok(Some(msg)) => {
                    self.dispatch_message(msg, &transport).await;
                }
                Ok(None) => {
                    disconnect_reason = Some("Transport closed unexpectedly".to_string());
                    break;
                }
                Err(err) => {
                    warn!("Codex RPC reader loop terminated with error: {err}");
                    disconnect_reason = Some(format!("Transport error: {err}"));
                    break;
                }
            }
        }
        if self.started.swap(false, Ordering::SeqCst) {
            let reason = disconnect_reason
                .unwrap_or_else(|| "Transport closed unexpectedly".to_string());
            {
                let mut timers = self.tool_timers.lock().await;
                for (_, h) in timers.drain() {
                    h.abort();
                }
            }
            {
                let mut pend = self.pending.lock().await;
                for (_, tx) in pend.drain() {
                    let _ = tx.send(Err(CodexRpcError {
                        code: -32000,
                        message: reason.clone(),
                        data: None,
                    }));
                }
            }
            if let Some(st) = &self.state {
                st.set_codex_state(false, self.is_authenticated(), "disconnected", self.account_info());
                st.set_service_health(
                    "codex-app-server",
                    "offline",
                    reason.clone(),
                );
            }
            self.notify_disconnected(&reason).await;
        }
    }

    async fn dispatch_message(
        self: &Arc<Self>,
        msg: Value,
        transport: &Arc<dyn CodexTransport>,
    ) {
        // 1. Response to outgoing request
        if msg.get("id").is_some() && msg.get("method").is_none() {
            if let Some(req_id) = msg.get("id").and_then(|v| v.as_u64()) {
                if let Some(tx) = self.pending.lock().await.remove(&req_id) {
                    if let Some(err_obj) = msg.get("error").filter(|v| !v.is_null()) {
                        let code = err_obj.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
                        let message = err_obj
                            .get("message")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Unknown RPC error")
                            .to_string();
                        let data = err_obj.get("data").cloned();
                        let _ = tx.send(Err(CodexRpcError {
                            code,
                            message,
                            data,
                        }));
                    } else {
                        let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                    }
                }
            }
            return;
        }

        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = msg
            .get("params")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));

        // 2. Server-initiated JSON-RPC request (contains both `id` and `method`)
        if let Some(rpc_id) = msg.get("id").filter(|v| !v.is_null()).cloned() {
            match method {
                "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                    let is_file_change = method == "item/fileChange/requestApproval";
                    let this = Arc::clone(self);
                    let tr = Arc::clone(transport);
                    tokio::spawn(async move {
                        this.handle_approval_request(rpc_id, params, tr, is_file_change)
                            .await;
                    });
                }
                "item/permissions/requestApproval" => {
                    let this = Arc::clone(self);
                    let tr = Arc::clone(transport);
                    tokio::spawn(async move {
                        this.handle_permissions_request(rpc_id, params, tr).await;
                    });
                }
                "mcpServer/elicitation/request" => {
                    let this = Arc::clone(self);
                    let tr = Arc::clone(transport);
                    tokio::spawn(async move {
                        this.handle_mcp_elicitation_request(rpc_id, params, tr)
                            .await;
                    });
                }
                "item/tool/requestUserInput" => {
                    let this = Arc::clone(self);
                    let tr = Arc::clone(transport);
                    tokio::spawn(async move {
                        this.handle_user_input_request(rpc_id, params, tr).await;
                    });
                }
                _ => {
                    warn!(
                        "Unsupported Codex server request method={method} id={rpc_id}; returning JSON-RPC -32601"
                    );
                    let _ = transport
                        .send(json!({
                            "jsonrpc": "2.0",
                            "id": rpc_id,
                            "error": {
                                "code": -32601,
                                "message": format!("Unsupported server request method: {method}"),
                            },
                        }))
                        .await;
                }
            }
            return;
        }

        let thread_id = params
            .get("threadId")
            .or_else(|| params.pointer("/thread/id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let turn_id = params
            .get("turnId")
            .or_else(|| params.pointer("/turn/id"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string);

        match method {
            "turn/started" => {
                let cbs = self.turn_started_callbacks.lock().await.clone();
                for cb in cbs {
                    cb(thread_id.clone(), turn_id.clone()).await;
                }
            }
            "item/started" => {
                let item = params.get("item").cloned().unwrap_or_else(|| params.clone());
                let cbs = self.item_started_callbacks.lock().await.clone();
                for cb in cbs {
                    cb(thread_id.clone(), turn_id.clone(), item.clone()).await;
                }
            }
            "item/reasoning/summaryTextDelta"
            | "item/reasoning/textDelta"
            | "item/reasoning/delta" => {
                let delta = params
                    .get("delta")
                    .or_else(|| params.get("text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if !delta.is_empty() {
                    let cbs = self.reasoning_delta_callbacks.lock().await.clone();
                    for cb in cbs {
                        cb(thread_id.clone(), turn_id.clone(), delta.clone()).await;
                    }
                }
            }
            "item/commandExecution/outputDelta" => {
                let delta = params
                    .get("delta")
                    .or_else(|| params.get("output"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if !delta.is_empty() {
                    let cbs = self.command_output_delta_callbacks.lock().await.clone();
                    for cb in cbs {
                        cb(thread_id.clone(), turn_id.clone(), delta.clone()).await;
                    }
                }
            }
            "item/agentMessage/delta" => {
                let delta = params
                    .get("delta")
                    .or_else(|| params.get("text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if !delta.is_empty() {
                    let cbs = self.delta_callbacks.lock().await.clone();
                    for cb in cbs {
                        cb(thread_id.clone(), turn_id.clone(), delta.clone()).await;
                    }
                }
            }
            "item/completed" => {
                let item = params.get("item").unwrap_or(&params);
                let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if matches!(item_type, "agentMessage" | "agent_message" | "AgentMessage") {
                    let extracted_choices = extract_item_choices(item);
                    let has_native_choices = extracted_choices.is_some();
                    if let Some(choices) = extracted_choices {
                        let cbs = self.agent_choices_callbacks.lock().await.clone();
                        for cb in cbs {
                            cb(thread_id.clone(), turn_id.clone(), choices.clone()).await;
                        }
                    }
                    // When Codex emits a native `request_user_input_async` agentMessage with
                    // structured `questions`, skip gluing its auto-generated bullet fallback text
                    // onto the spoken/displayed message; the UI renders interactive buttons instead.
                    let text = if has_native_choices {
                        None
                    } else {
                        item.get("text")
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string)
                    };
                    let cbs = self.agent_message_completed_callbacks.lock().await.clone();
                    for cb in cbs {
                        cb(thread_id.clone(), turn_id.clone(), text.clone()).await;
                    }
                } else if item_type == "reasoning" {
                    if let Some(summary) = extract_reasoning_summary(item) {
                        let cbs = self.reasoning_completed_callbacks.lock().await.clone();
                        for cb in cbs {
                            cb(thread_id.clone(), turn_id.clone(), summary.clone()).await;
                        }
                    }
                } else if matches!(item_type, "contextCompaction" | "context_compaction") {
                    let cbs = self.thread_compacted_callbacks.lock().await.clone();
                    for cb in cbs {
                        cb(thread_id.clone(), turn_id.clone()).await;
                    }
                } else if let Some((tool_name, summary)) = extract_tool_call_summary(item) {
                    let cbs = self.tool_completed_callbacks.lock().await.clone();
                    for cb in cbs {
                        cb(
                            thread_id.clone(),
                            turn_id.clone(),
                            tool_name.clone(),
                            summary.clone(),
                        )
                        .await;
                    }
                }
            }
            "item/mcpToolCall/progress" => {
                let item_part = params
                    .get("itemId")
                    .or_else(|| params.get("tool"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool");
                let call_key = format!("{thread_id}:{item_part}");
                let label = params
                    .get("message")
                    .or_else(|| params.get("tool"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Выполняю запрос")
                    .to_string();
                let mut timers = self.tool_timers.lock().await;
                if let std::collections::hash_map::Entry::Vacant(entry) = timers.entry(call_key) {
                    let delay = Duration::from_secs_f64(
                        self.config.tool_progress_feedback_sec.max(0.01),
                    );
                    let callbacks = Arc::clone(&self.tool_progress_callbacks);
                    let timers_ref = Arc::clone(&self.tool_timers);
                    let key_clone = entry.key().clone();
                    let handle = tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        let cbs = callbacks.lock().await.clone();
                        for cb in cbs {
                            cb(thread_id.clone(), turn_id.clone(), label.clone()).await;
                        }
                        timers_ref.lock().await.remove(&key_clone);
                    });
                    entry.insert(handle);
                }
            }
            "turn/completed" => {
                {
                    let prefix = format!("{thread_id}:");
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
                let cbs = self.turn_completed_callbacks.lock().await.clone();
                for cb in cbs {
                    cb(thread_id.clone(), turn_id.clone(), params.clone()).await;
                }
            }
            "thread/tokenUsage/updated" => {
                if let Some(usage) = parse_thread_token_usage(&params) {
                    let cbs = self.token_usage_callbacks.lock().await.clone();
                    for cb in cbs {
                        cb(thread_id.clone(), turn_id.clone(), usage).await;
                    }
                }
            }
            "thread/compacted" => {
                let cbs = self.thread_compacted_callbacks.lock().await.clone();
                for cb in cbs {
                    cb(thread_id.clone(), turn_id.clone()).await;
                }
            }
            "thread/realtime/started" => {
                let version = params
                    .get("version")
                    .and_then(|v| v.as_str())
                    .unwrap_or("v3")
                    .to_string();
                let realtime_session_id = params
                    .get("realtimeSessionId")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                let _ = self.realtime_tx.send(RealtimeNotification::Started {
                    thread_id,
                    version,
                    realtime_session_id,
                });
            }
            "thread/realtime/sdp" => {
                if let Some(sdp) = params.get("sdp").and_then(|v| v.as_str()) {
                    let _ = self.realtime_tx.send(RealtimeNotification::Sdp {
                        thread_id,
                        sdp: sdp.to_string(),
                    });
                }
            }
            "thread/realtime/transcript/delta" => {
                let role = params
                    .get("role")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let delta = params
                    .get("delta")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let _ = self.realtime_tx.send(RealtimeNotification::TranscriptDelta {
                    thread_id,
                    role,
                    delta,
                });
            }
            "thread/realtime/transcript/done" => {
                let role = params
                    .get("role")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let text = params
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let _ = self.realtime_tx.send(RealtimeNotification::TranscriptDone {
                    thread_id,
                    role,
                    text,
                });
            }
            "thread/realtime/item/transcript/delta" => {
                let item_id = params
                    .get("itemId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let delta = params
                    .get("delta")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let _ = self.realtime_tx.send(RealtimeNotification::ItemTranscriptDelta {
                    thread_id,
                    item_id,
                    delta,
                });
            }
            "thread/realtime/item/started" => {
                let item = params.get("item").cloned().unwrap_or(Value::Null);
                let _ = self
                    .realtime_tx
                    .send(RealtimeNotification::ItemStarted { thread_id, item });
            }
            "thread/realtime/item/completed" => {
                let item = params.get("item").cloned().unwrap_or(Value::Null);
                let _ = self
                    .realtime_tx
                    .send(RealtimeNotification::ItemCompleted { thread_id, item });
            }
            "thread/realtime/itemAdded" => {
                let item = params.get("item").cloned().unwrap_or(Value::Null);
                let _ = self
                    .realtime_tx
                    .send(RealtimeNotification::ItemAdded { thread_id, item });
            }
            "thread/realtime/error" => {
                let message = params
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Unknown realtime error")
                    .to_string();
                let _ = self
                    .realtime_tx
                    .send(RealtimeNotification::Error { thread_id, message });
            }
            "thread/realtime/closed" => {
                let reason = params
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                let _ = self
                    .realtime_tx
                    .send(RealtimeNotification::Closed { thread_id, reason });
            }
            _ => {}
        }
    }

    async fn resolve_approval_decision(
        &self,
        rpc_id: Value,
        command: String,
        params: Value,
    ) -> ApprovalDecision {
        let req = CodexApprovalRequest {
            request_id: rpc_id,
            thread_id: params
                .get("threadId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            turn_id: params
                .get("turnId")
                .and_then(|v| v.as_str())
                .map(ToString::to_string),
            command,
            reason: params
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            raw_params: params,
        };

        let handler_cfg = {
            let guard = self.approval_handler.lock().await;
            guard
                .as_ref()
                .map(|c| (Arc::clone(&c.callback), c.inner_timeout_sec))
        };

        match handler_cfg {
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
        }
    }

    fn is_never_approval(&self) -> bool {
        self.config.approval_policy == "never"
    }

    async fn handle_approval_request(
        self: Arc<Self>,
        rpc_id: Value,
        params: Value,
        transport: Arc<dyn CodexTransport>,
        is_file_change: bool,
    ) {
        if self.is_never_approval() {
            let kind = if is_file_change {
                "fileChange"
            } else {
                "commandExecution"
            };
            info!(
                "Auto-approving item/{kind}/requestApproval under approval_policy=never (id={rpc_id})"
            );
            let _ = transport
                .send(json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "result": { "decision": "accept" },
                }))
                .await;
            return;
        }

        let default_label = if is_file_change {
            "изменить файлы"
        } else {
            "выполнить системную команду"
        };
        let command = params
            .get("command")
            .or_else(|| params.get("parsedCmd"))
            .or_else(|| params.get("description"))
            .or_else(|| params.get("reason"))
            .or_else(|| params.get("grantRoot"))
            .and_then(|v| v.as_str())
            .unwrap_or(default_label)
            .to_string();

        let decision = self
            .resolve_approval_decision(rpc_id.clone(), command, params)
            .await;

        let _ = transport
            .send(json!({
                "jsonrpc": "2.0",
                "id": rpc_id,
                "result": { "decision": decision.rpc_value() },
            }))
            .await;
    }

    async fn handle_permissions_request(
        self: Arc<Self>,
        rpc_id: Value,
        params: Value,
        transport: Arc<dyn CodexTransport>,
    ) {
        let requested_permissions = params
            .get("permissions")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));

        if self.is_never_approval() {
            info!(
                "Auto-approving item/permissions/requestApproval with scope=session under approval_policy=never (id={rpc_id})"
            );
            let _ = transport
                .send(json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "result": {
                        "permissions": requested_permissions,
                        "scope": "session",
                    },
                }))
                .await;
            return;
        }

        let command = params
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("запрос дополнительных разрешений")
            .to_string();

        let decision = self
            .resolve_approval_decision(rpc_id.clone(), command, params)
            .await;

        let granted = if decision.approved {
            requested_permissions
        } else {
            json!({})
        };

        let _ = transport
            .send(json!({
                "jsonrpc": "2.0",
                "id": rpc_id,
                "result": {
                    "permissions": granted,
                    "scope": "turn",
                },
            }))
            .await;
    }

    async fn handle_mcp_elicitation_request(
        self: Arc<Self>,
        rpc_id: Value,
        params: Value,
        transport: Arc<dyn CodexTransport>,
    ) {
        let server_name = params
            .get("serverName")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let mode = params.get("mode").and_then(|v| v.as_str());

        let allowed_server = self.is_never_approval() || is_trusted_internal_mcp_server(server_name);
        let action = if allowed_server && is_auto_approvable_elicitation(&params) {
            info!(
                "Auto-accepting MCP elicitation/approval for server={server_name} policy={} id={rpc_id}",
                self.config.approval_policy
            );
            "accept"
        } else {
            warn!(
                "Declining MCP elicitation request for server={server_name} mode={mode:?} id={rpc_id}"
            );
            "decline"
        };

        let _ = transport
            .send(json!({
                "jsonrpc": "2.0",
                "id": rpc_id,
                "result": { "action": action },
            }))
            .await;
    }

    async fn handle_user_input_request(
        &self,
        rpc_id: Value,
        params: Value,
        transport: Arc<dyn CodexTransport>,
    ) {
        let thread_id = params
            .get("threadId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let turn_id = params
            .get("turnId")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);

        let questions = parse_codex_user_input_questions(&params);
        let handler = self.user_input_handler.lock().await.clone();

        let answers_map = if let (Some(cb), false) = (handler, questions.is_empty()) {
            let req = CodexUserInputRequest {
                request_id: rpc_id.clone(),
                thread_id,
                turn_id,
                questions,
                raw_params: params,
            };
            let timeout_sec = self.config.approval_timeout_sec.max(180.0);
            match tokio::time::timeout(Duration::from_secs_f64(timeout_sec), cb(req)).await {
                Ok(ans) => ans,
                Err(_) => {
                    warn!("Timed out waiting for user input response (id={rpc_id})");
                    HashMap::new()
                }
            }
        } else {
            warn!(
                "Received item/tool/requestUserInput (id={rpc_id}) with no handler or empty questions; replying with empty answers"
            );
            HashMap::new()
        };

        let mut rpc_answers = serde_json::Map::new();
        for (qid, vals) in answers_map {
            rpc_answers.insert(qid, json!({ "answers": vals }));
        }

        let _ = transport
            .send(json!({
                "jsonrpc": "2.0",
                "id": rpc_id,
                "result": { "answers": rpc_answers },
            }))
            .await;
    }

    fn mock_response(&self, method: &str) -> Value {
        let seq = self.next_id.fetch_add(1, Ordering::SeqCst);
        match method {
            "account/read" => json!({ "authenticated": true, "planType": "mock" }),
            "skills/list" => json!({ "data": [] }),
            "thread/start" => json!({ "thread": { "id": format!("mock-thread-{seq}") } }),
            "thread/compact/start" => json!({}),
            "turn/start" => json!({ "turn": { "id": format!("mock-turn-{seq}") } }),
            _ => json!({ "ok": true }),
        }
    }
}

fn extract_item_choices(item: &Value) -> Option<TranscriptChoices> {
    let arr = item.get("questions").and_then(|v| v.as_array())?;
    for q in arr {
        let Some(obj) = q.as_object() else {
            continue;
        };
        let question = obj
            .get("title")
            .or_else(|| obj.get("question"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let allow_custom = obj
            .get("isOther")
            .or_else(|| obj.get("allowCustom"))
            .or_else(|| obj.get("allow_custom"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let Some(opts) = obj.get("options").and_then(|v| v.as_array()) else {
            continue;
        };
        let mut options = Vec::new();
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
        if !options.is_empty() {
            return Some(TranscriptChoices {
                question,
                options,
                allow_custom,
            });
        }
    }
    None
}

fn parse_codex_user_input_questions(params: &Value) -> Vec<UserInputQuestion> {
    let Some(arr) = params.get("questions").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (idx, item) in arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let id = obj
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("q{}", idx + 1));
        let header = obj
            .get("header")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let question = obj
            .get("question")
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

fn is_trusted_internal_mcp_server(server_name: &str) -> bool {
    matches!(
        server_name,
        "engram-media-mcp"
            | "engram-tasks-mcp"
            | "engram-memory-mcp"
            | "engram_media_mcp"
            | "engram_tasks_mcp"
            | "engram_memory_mcp"
    )
}

fn is_auto_approvable_elicitation(params: &Value) -> bool {
    let mode = params.get("mode").and_then(|v| v.as_str());
    if mode == Some("url") {
        return false;
    }
    if mode.is_some_and(|m| !matches!(m, "form" | "openai/form" | "openaiForm")) {
        return false;
    }

    let schema = params.get("requestedSchema");
    let has_required_fields = schema
        .and_then(|s| s.get("required"))
        .and_then(|v| v.as_array())
        .is_some_and(|arr| !arr.is_empty());
    if has_required_fields {
        return false;
    }

    let props_empty = schema
        .and_then(|s| s.get("properties"))
        .and_then(|v| v.as_object())
        .is_none_or(|props| props.is_empty());

    let meta_approval = params
        .get("_meta")
        .and_then(|v| v.as_object())
        .is_some_and(|meta| {
            meta.contains_key("codex_approval")
                || meta.get("type").and_then(|t| t.as_str()) == Some("approval")
                || meta.get("approval").and_then(|a| a.as_bool()) == Some(true)
                || meta
                    .keys()
                    .any(|k| k.to_ascii_lowercase().contains("approval"))
        });

    props_empty || meta_approval
}

fn parse_u64_field(obj: &Value, camel: &str, snake: &str) -> u64 {
    obj.get(camel)
        .or_else(|| obj.get(snake))
        .and_then(|v| v.as_u64().or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok())))
        .unwrap_or(0)
}

pub(crate) fn parse_thread_token_usage(params: &Value) -> Option<ThreadTokenUsage> {
    let tu = params
        .get("tokenUsage")
        .or_else(|| params.get("token_usage"))?;
    let last = tu.get("last");
    let total = tu.get("total");
    if last.is_none() && total.is_none() {
        return None;
    }

    let (last_input_tokens, last_cached_input_tokens, last_output_tokens, last_total_tokens) =
        if let Some(l) = last {
            let input = parse_u64_field(l, "inputTokens", "input_tokens");
            let cached = parse_u64_field(l, "cachedInputTokens", "cached_input_tokens");
            let output = parse_u64_field(l, "outputTokens", "output_tokens");
            let tot = parse_u64_field(l, "totalTokens", "total_tokens");
            (if input > 0 { input } else { tot }, cached, output, tot)
        } else {
            (0, 0, 0, 0)
        };

    let (total_input_tokens, total_output_tokens) = if let Some(t) = total {
        (
            parse_u64_field(t, "inputTokens", "input_tokens"),
            parse_u64_field(t, "outputTokens", "output_tokens"),
        )
    } else {
        (0, 0)
    };

    let model_context_window = tu
        .get("modelContextWindow")
        .or_else(|| tu.get("model_context_window"))
        .and_then(|v| v.as_u64().or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok())));

    Some(ThreadTokenUsage {
        last_input_tokens,
        last_cached_input_tokens,
        last_output_tokens,
        last_total_tokens,
        total_input_tokens,
        total_output_tokens,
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
        "mcpToolCall" | "mcp_tool_call" => {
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
            let args_brief = item
                .get("arguments")
                .filter(|v| !v.is_null())
                .map(|v| match v {
                    Value::String(s) => truncate_chars(s, 100),
                    other => truncate_chars(&other.to_string(), 100),
                })
                .filter(|s| !s.is_empty() && s != "{}");
            let summary = match args_brief {
                Some(args) => format!("{status} ({args})"),
                None => status.to_string(),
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
            let summary = if cmd.is_empty() {
                status.to_string()
            } else {
                format!("{status}: `{cmd}`")
            };
            Some(("shell".to_string(), summary))
        }
        "webSearch" | "web_search" | "web_search_call" => {
            let (label, detail) = extract_web_search_label_and_detail(item);
            let status = item
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let summary = match detail {
                Some(d) if status == "failed" => format!("failed: {label}: {d}"),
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
        "mcpToolCall" | "mcp_tool_call" => {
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
    use tokio::sync::mpsc;

    struct MockRealtimeTransport {
        sent: Mutex<Vec<Value>>,
        inbound_tx: mpsc::UnboundedSender<Option<Value>>,
        inbound_rx: Mutex<mpsc::UnboundedReceiver<Option<Value>>>,
    }

    impl MockRealtimeTransport {
        fn new() -> Arc<Self> {
            let (inbound_tx, inbound_rx) = mpsc::unbounded_channel();
            Arc::new(Self {
                sent: Mutex::new(Vec::new()),
                inbound_tx,
                inbound_rx: Mutex::new(inbound_rx),
            })
        }
    }

    #[async_trait]
    impl CodexTransport for MockRealtimeTransport {
        async fn start(&self) -> Result<()> {
            Ok(())
        }
        async fn send(&self, payload: Value) -> Result<()> {
            let method = payload.get("method").and_then(|v| v.as_str()).unwrap_or("");
            let id = payload.get("id").cloned();
            self.sent.lock().await.push(payload.clone());
            if let Some(id) = id {
                let result = match method {
                    "initialize" => json!({ "codexHome": "/tmp/mock" }),
                    "account/read" => json!({ "account": { "type": "chatgpt", "planType": "plus" } }),
                    "thread/realtime/listVoices" => json!({ "voices": { "v3": ["marin", "juniper"] } }),
                    _ => json!({}),
                };
                let _ = self.inbound_tx.send(Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result
                })));
            }
            Ok(())
        }
        async fn receive(&self) -> Result<Option<Value>> {
            Ok(self.inbound_rx.lock().await.recv().await.flatten())
        }
        async fn close(&self) -> Result<()> {
            let _ = self.inbound_tx.send(None);
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_realtime_rpc_methods_and_notifications() {
        let transport = MockRealtimeTransport::new();
        let client = CodexRpcClient::new(
            CodexConfig::default(),
            None,
            Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
        );
        client.start().await.expect("start");
        let mut rx = client.subscribe_realtime();

        let voices = client.realtime_list_voices().await.expect("list_voices");
        assert_eq!(voices["voices"]["v3"][0], "marin");

        client
            .realtime_start(RealtimeStartParams {
                thread_id: "thr-1".to_string(),
                sdp: "v=0\r\n".to_string(),
                prompt: Some("Отвечай кратко".to_string()),
            })
            .await
            .expect("realtime_start");

        // Emit realtime notifications from server
        let _ = transport.inbound_tx.send(Some(json!({
            "jsonrpc": "2.0",
            "method": "thread/realtime/started",
            "params": { "threadId": "thr-1", "version": "v3", "realtimeSessionId": "rt-1" }
        })));
        let _ = transport.inbound_tx.send(Some(json!({
            "jsonrpc": "2.0",
            "method": "thread/realtime/sdp",
            "params": { "threadId": "thr-1", "sdp": "v=0\r\na=ice-lite\r\n" }
        })));
        let _ = transport.inbound_tx.send(Some(json!({
            "jsonrpc": "2.0",
            "method": "thread/realtime/transcript/delta",
            "params": { "threadId": "thr-1", "role": "user", "delta": "Привет" }
        })));
        let _ = transport.inbound_tx.send(Some(json!({
            "jsonrpc": "2.0",
            "method": "thread/realtime/transcript/done",
            "params": { "threadId": "thr-1", "role": "assistant", "text": "Привет!" }
        })));
        let _ = transport.inbound_tx.send(Some(json!({
            "jsonrpc": "2.0",
            "method": "thread/realtime/closed",
            "params": { "threadId": "thr-1", "reason": "stopped" }
        })));

        assert!(matches!(
            rx.recv().await.unwrap(),
            RealtimeNotification::Started { version, .. } if version == "v3"
        ));
        assert!(matches!(
            rx.recv().await.unwrap(),
            RealtimeNotification::Sdp { sdp, .. } if sdp.contains("ice-lite")
        ));
        assert!(matches!(
            rx.recv().await.unwrap(),
            RealtimeNotification::TranscriptDelta { role, delta, .. } if role == "user" && delta == "Привет"
        ));
        assert!(matches!(
            rx.recv().await.unwrap(),
            RealtimeNotification::TranscriptDone { role, text, .. } if role == "assistant" && text == "Привет!"
        ));
        assert!(matches!(
            rx.recv().await.unwrap(),
            RealtimeNotification::Closed { reason, .. } if reason.as_deref() == Some("stopped")
        ));

        client.realtime_stop("thr-1").await.expect("realtime_stop");
        let sent = transport.sent.lock().await;
        let start_req = sent
            .iter()
            .find(|v| v.get("method").and_then(|m| m.as_str()) == Some("thread/realtime/start"))
            .unwrap();
        assert_eq!(start_req["params"]["version"], "v3");
        assert_eq!(start_req["params"]["outputModality"], "audio");
        assert_eq!(start_req["params"]["transport"]["type"], "webrtc");
        assert!(start_req["params"].get("voice").is_none());
    }

    #[test]
    fn trusted_internal_mcp_rejects_unknown() {
        assert!(is_trusted_internal_mcp_server("engram-tasks-mcp"));
        assert!(!is_trusted_internal_mcp_server("unknown-mcp"));
    }

    #[tokio::test]
    async fn test_reasoning_and_tool_notifications() {
        let transport = MockRealtimeTransport::new();
        let client = CodexRpcClient::new(
            CodexConfig::default(),
            None,
            Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
        );
        client.start().await.expect("start");

        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let e1 = Arc::clone(&events);
        client
            .on_turn_started(Arc::new(move |tid, turn_id| {
                let e = Arc::clone(&e1);
                Box::pin(async move {
                    e.lock()
                        .await
                        .push(format!("turn_started:{tid}:{}", turn_id.unwrap_or_default()));
                })
            }))
            .await;
        let e2 = Arc::clone(&events);
        client
            .on_item_started(Arc::new(move |_tid, _turn_id, item| {
                let e = Arc::clone(&e2);
                Box::pin(async move {
                    if let Some(info) = describe_started_item(&item) {
                        e.lock()
                            .await
                            .push(format!("item_started:{}:{}", info.item_id, info.label));
                    }
                })
            }))
            .await;
        let e3 = Arc::clone(&events);
        client
            .on_reasoning_delta(Arc::new(move |_tid, _turn_id, delta| {
                let e = Arc::clone(&e3);
                Box::pin(async move {
                    e.lock().await.push(format!("reasoning_delta:{delta}"));
                })
            }))
            .await;
        let e4 = Arc::clone(&events);
        client
            .on_command_output_delta(Arc::new(move |_tid, _turn_id, delta| {
                let e = Arc::clone(&e4);
                Box::pin(async move {
                    e.lock().await.push(format!("cmd_out:{delta}"));
                })
            }))
            .await;
        let e5 = Arc::clone(&events);
        client
            .on_tool_completed(Arc::new(move |_tid, _turn_id, name, summary| {
                let e = Arc::clone(&e5);
                Box::pin(async move {
                    e.lock().await.push(format!("tool_done:{name}:{summary}"));
                })
            }))
            .await;

        for msg in [
            json!({ "method": "turn/started", "params": { "threadId": "thr-1", "turn": { "id": "turn-9" } } }),
            json!({ "method": "item/started", "params": { "threadId": "thr-1", "turnId": "turn-9", "item": { "id": "it-1", "type": "reasoning" } } }),
            json!({ "method": "item/reasoning/summaryTextDelta", "params": { "threadId": "thr-1", "turnId": "turn-9", "delta": "Думаю..." } }),
            json!({ "method": "item/started", "params": { "threadId": "thr-1", "turnId": "turn-9", "item": { "id": "it-2", "type": "commandExecution", "command": "ls -la" } } }),
            json!({ "method": "item/commandExecution/outputDelta", "params": { "threadId": "thr-1", "turnId": "turn-9", "delta": "file1\n" } }),
            json!({ "method": "item/completed", "params": { "threadId": "thr-1", "turnId": "turn-9", "item": { "id": "it-2", "type": "commandExecution", "command": "ls -la", "status": "completed" } } }),
        ] {
            let _ = transport.inbound_tx.send(Some(msg));
        }

        tokio::time::sleep(Duration::from_millis(80)).await;
        let captured = events.lock().await.clone();
        assert_eq!(
            captured,
            vec![
                "turn_started:thr-1:turn-9",
                "item_started:it-1:Обдумывание",
                "reasoning_delta:Думаю...",
                "item_started:it-2:shell",
                "cmd_out:file1\n",
                "tool_done:shell:completed: `ls -la`",
            ]
        );
    }

    #[tokio::test]
    async fn test_start_turn_includes_summary_detailed_and_web_search_labels() {
        let transport = MockRealtimeTransport::new();
        let client = CodexRpcClient::new(
            CodexConfig::default(),
            None,
            Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
        );
        client.start().await.expect("start");

        let tid = client.start_turn("thr-1", "Привет", Some("low")).await.expect("start_turn");
        assert!(!tid.is_empty());

        let sent = transport.sent.lock().await;
        let turn_start = sent
            .iter()
            .find(|v| v.get("method").and_then(|m| m.as_str()) == Some("turn/start"))
            .expect("turn/start payload");
        assert_eq!(turn_start["params"]["summary"], "concise");
        assert_eq!(turn_start["params"]["effort"], "low");

        // Test describe_started_item & extract_tool_call_summary for webSearch / web_search / web_search_call
        let ws_search = json!({
            "id": "ws-1",
            "type": "webSearch",
            "query": "новости Rust"
        });
        let started = describe_started_item(&ws_search).expect("webSearch started");
        assert_eq!(started.label, "Поиск в сети");
        assert_eq!(started.detail.as_deref(), Some("«новости Rust»"));
        let (name, summary) = extract_tool_call_summary(&ws_search).expect("webSearch summary");
        assert_eq!(name, "web_search");
        assert_eq!(summary, "Поиск в сети: «новости Rust»");

        let ws_open = json!({
            "id": "ws-2",
            "type": "web_search_call",
            "action": { "type": "open_page", "url": "https://example.com/docs" }
        });
        let started_open = describe_started_item(&ws_open).expect("web_search_call open");
        assert_eq!(started_open.label, "Открывает сайт");
        assert_eq!(started_open.detail.as_deref(), Some("https://example.com/docs"));
        let (name_open, summary_open) = extract_tool_call_summary(&ws_open).expect("open summary");
        assert_eq!(name_open, "web_search");
        assert_eq!(summary_open, "Открывает сайт: https://example.com/docs");
    }

    #[tokio::test]
    async fn test_compact_thread_and_token_usage_notifications() {
        let transport = MockRealtimeTransport::new();
        let client = CodexRpcClient::new(
            CodexConfig::default(),
            None,
            Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
        );
        client.start().await.expect("start");

        let usages = Arc::new(Mutex::new(Vec::<(String, ThreadTokenUsage)>::new()));
        let compacted = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));

        let u_ref = Arc::clone(&usages);
        client
            .on_token_usage(Arc::new(move |tid, _turn_id, usage| {
                let u = Arc::clone(&u_ref);
                Box::pin(async move {
                    u.lock().await.push((tid, usage));
                })
            }))
            .await;

        let c_ref = Arc::clone(&compacted);
        client
            .on_thread_compacted(Arc::new(move |tid, turn_id| {
                let c = Arc::clone(&c_ref);
                Box::pin(async move {
                    c.lock().await.push((tid, turn_id));
                })
            }))
            .await;

        client
            .compact_thread("thr-voice-1")
            .await
            .expect("compact_thread");
        {
            let sent = transport.sent.lock().await;
            let compact_req = sent
                .iter()
                .find(|v| v.get("method").and_then(|m| m.as_str()) == Some("thread/compact/start"))
                .expect("thread/compact/start request");
            assert_eq!(compact_req["params"]["threadId"], "thr-voice-1");
        }

        for msg in [
            json!({
                "method": "thread/tokenUsage/updated",
                "params": {
                    "threadId": "thr-voice-1",
                    "turnId": "turn-7",
                    "tokenUsage": {
                        "last": {
                            "inputTokens": 72500,
                            "cachedInputTokens": 60000,
                            "outputTokens": 240,
                            "reasoningOutputTokens": 40,
                            "totalTokens": 72740
                        },
                        "total": {
                            "inputTokens": 410000,
                            "cachedInputTokens": 350000,
                            "outputTokens": 1200,
                            "reasoningOutputTokens": 200,
                            "totalTokens": 411200
                        },
                        "modelContextWindow": 400000
                    }
                }
            }),
            json!({
                "method": "item/completed",
                "params": {
                    "threadId": "thr-voice-1",
                    "turnId": "turn-compact-1",
                    "item": { "id": "cc-1", "type": "contextCompaction" }
                }
            }),
            json!({
                "method": "thread/compacted",
                "params": {
                    "threadId": "thr-voice-1",
                    "turnId": "turn-compact-1"
                }
            }),
        ] {
            let _ = transport.inbound_tx.send(Some(msg));
        }

        tokio::time::sleep(Duration::from_millis(80)).await;
        let captured_usage = usages.lock().await.clone();
        assert_eq!(captured_usage.len(), 1);
        assert_eq!(captured_usage[0].0, "thr-voice-1");
        assert_eq!(captured_usage[0].1.last_input_tokens, 72_500);
        assert_eq!(captured_usage[0].1.last_cached_input_tokens, 60_000);
        assert_eq!(captured_usage[0].1.model_context_window, Some(400_000));

        let captured_compacted = compacted.lock().await.clone();
        assert_eq!(captured_compacted.len(), 2);
        assert_eq!(captured_compacted[0].0, "thr-voice-1");
        assert_eq!(captured_compacted[1].0, "thr-voice-1");
    }

    #[tokio::test]
    async fn test_start_thread_and_turn_with_voice_model_and_service_tier() {
        let transport = MockRealtimeTransport::new();
        let client = CodexRpcClient::new(
            CodexConfig::default(),
            None,
            Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
        );
        client.start().await.expect("start");

        let _ = client
            .start_thread_with_options("voice", None, None, Some("gpt-6-luna"), Some("fast"))
            .await;
        let _ = client
            .start_turn_with_options(
                "thr-1",
                "Сколько времени?",
                Some("low"),
                Some("gpt-6-luna"),
                Some("fast"),
            )
            .await
            .expect("start_turn_with_options");
        let _ = client
            .start_turn_with_options("thr-1", "Без опций", Some("low"), Some("  "), None)
            .await
            .expect("start_turn_with_options empty");

        let sent = transport.sent.lock().await;
        let thread_req = sent
            .iter()
            .find(|v| v.get("method").and_then(|m| m.as_str()) == Some("thread/start"))
            .expect("thread/start");
        assert_eq!(thread_req["params"]["model"], "gpt-6-luna");
        assert_eq!(thread_req["params"]["serviceTier"], "fast");
        assert_eq!(thread_req["params"]["developerInstructions"], "voice");
        assert!(thread_req["params"].get("instructions").is_none());
        assert!(thread_req["params"].get("metadata").is_none());
        assert_eq!(thread_req["params"]["config"]["model_reasoning_effort"], "low");
        assert_eq!(
            thread_req["params"]["config"]["model_reasoning_summary"],
            "concise"
        );

        let turn_reqs: Vec<&Value> = sent
            .iter()
            .filter(|v| v.get("method").and_then(|m| m.as_str()) == Some("turn/start"))
            .collect();
        assert_eq!(turn_reqs.len(), 2);
        assert_eq!(turn_reqs[0]["params"]["model"], "gpt-6-luna");
        assert_eq!(turn_reqs[0]["params"]["serviceTier"], "fast");
        assert!(turn_reqs[1]["params"].get("model").is_none());
        assert!(turn_reqs[1]["params"].get("serviceTier").is_none());
    }
}
