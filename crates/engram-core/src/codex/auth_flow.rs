use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use regex::Regex;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use tracing::{info, warn};
use url::Url;

use crate::codex::rpc_client::{find_binary_in_path, terminate_child};
use crate::config::CodexConfig;
use crate::state::{iso_utc, CodexAuthFlowState, StateStore};

pub const DEMO_VERIFICATION_URL: &str = "https://auth.openai.com/codex/device";
pub const DEMO_USER_CODE: &str = "DEMO-4242";

pub type AuthenticatedCallback =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

pub fn strip_ansi(text: &str) -> String {
    static ANSI_RE: OnceLock<Regex> = OnceLock::new();
    let re = ANSI_RE.get_or_init(|| {
        Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b\[[0-?]*[ -/]*[@-~]|\x1b[@-Z\\-_]")
            .unwrap()
    });
    re.replace_all(text, "")
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

pub fn extract_verification_url(text: &str) -> Option<String> {
    static HTTPS_RE: OnceLock<Regex> = OnceLock::new();
    let re = HTTPS_RE.get_or_init(|| Regex::new(r#"(?i)https://[^\s<>"'\)\]]+"#).unwrap());
    let cleaned = strip_ansi(text);
    let mut candidates = Vec::new();
    for m in re.find_iter(&cleaned) {
        let raw = m.as_str().trim_end_matches([
            '.', ',', ';', ':', '!', '?', ')', '\'', ']', '"', '>',
        ]);
        if raw.is_empty() || raw.chars().any(|ch| (ch as u32) < 32) {
            continue;
        }
        let Ok(parsed) = Url::parse(raw) else {
            continue;
        };
        if parsed.scheme() != "https"
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            continue;
        }
        candidates.push(raw.to_string());
    }
    if candidates.is_empty() {
        return None;
    }
    for cand in &candidates {
        if let Ok(parsed) = Url::parse(cand) {
            let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
            if host == "auth.openai.com" || parsed.path().to_ascii_lowercase().contains("/device") {
                return Some(cand.clone());
            }
        }
    }
    candidates.into_iter().next()
}

pub fn extract_user_code(text: &str) -> Option<String> {
    static ANY_URL_RE: OnceLock<Regex> = OnceLock::new();
    static CODE_RE: OnceLock<Regex> = OnceLock::new();
    let url_re = ANY_URL_RE.get_or_init(|| Regex::new(r"[a-zA-Z][a-zA-Z0-9+.\-]*://\S+").unwrap());
    let code_re = CODE_RE.get_or_init(|| Regex::new(r"[A-Z0-9]{4,5}-[A-Z0-9]{4,5}").unwrap());

    let cleaned = strip_ansi(text);
    let without_urls = url_re.replace_all(&cleaned, " ");
    let mut fallback: Option<String> = None;

    for raw_line in without_urls.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut matches = Vec::new();
        for m in code_re.find_iter(line) {
            let start = m.start();
            let end = m.end();
            let prev_bad = line[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '-' || c == '/');
            let next_bad = line[end..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '-' || c == '/');
            if prev_bad || next_bad {
                continue;
            }
            let cand = m.as_str();
            if cand.chars().all(|c| c.is_ascii_digit() || c == '-') {
                continue;
            }
            matches.push(cand.to_string());
        }
        if matches.is_empty() {
            continue;
        }
        if matches.iter().any(|m| m == line) {
            return Some(line.to_string());
        }
        let lowered = line.to_lowercase();
        if lowered.contains("code") || lowered.contains("код") {
            return Some(matches[0].clone());
        }
        if fallback.is_none() {
            fallback = Some(matches[0].clone());
        }
    }
    fallback
}

pub fn sanitize_safe_error(text: &str, max_len: usize) -> String {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        vec![
            Regex::new(r"eyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}(?:\.[A-Za-z0-9_\-]+)?").unwrap(),
            Regex::new(r"\bsk-[A-Za-z0-9_\-]{12,}\b").unwrap(),
            Regex::new(r"(?i)\bbearer\s+[A-Za-z0-9._\-+/=]{8,}").unwrap(),
            Regex::new(
                r#"(?i)"(?:access_token|refresh_token|id_token|token|cookie|secret|api_key|OPENAI_API_KEY)"\s*:\s*"[^"]*""#,
            )
            .unwrap(),
            Regex::new(r"(?i)\b(?:access_token|refresh_token|id_token|cookie|set-cookie|api_key)\s*[:=]\s*\S+").unwrap(),
        ]
    });
    let mut cleaned = strip_ansi(text);
    for p in patterns {
        cleaned = p.replace_all(&cleaned, "[REDACTED]").to_string();
    }
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = collapsed.chars().collect();
    if chars.len() > max_len && max_len > 1 {
        let prefix: String = chars[..max_len - 1].iter().collect();
        format!("{}…", prefix.trim_end())
    } else {
        collapsed
    }
}

struct AuthInner {
    flow: CodexAuthFlowState,
    session_seq: u64,
    ready_signaled: bool,
    ready_notify: Arc<Notify>,
    child: Option<Arc<Mutex<Child>>>,
    monitor_task: Option<JoinHandle<()>>,
}

pub struct CodexDeviceAuthManager {
    config: CodexConfig,
    state_store: Option<StateStore>,
    on_authenticated: Option<AuthenticatedCallback>,
    demo_mode: bool,
    timeout: Duration,
    command_override: Option<Vec<String>>,
    terminate_grace: Duration,
    inner: Arc<Mutex<AuthInner>>,
}

impl CodexDeviceAuthManager {
    pub fn new(
        config: CodexConfig,
        state_store: Option<StateStore>,
        on_authenticated: Option<AuthenticatedCallback>,
        demo_mode: bool,
    ) -> Arc<Self> {
        Self::with_options(
            config,
            state_store,
            on_authenticated,
            demo_mode,
            Duration::from_secs(900),
            None,
            Duration::from_secs(3),
        )
    }

    pub fn with_options(
        config: CodexConfig,
        state_store: Option<StateStore>,
        on_authenticated: Option<AuthenticatedCallback>,
        demo_mode: bool,
        timeout: Duration,
        command_override: Option<Vec<String>>,
        terminate_grace: Duration,
    ) -> Arc<Self> {
        let flow = CodexAuthFlowState::default();
        if let Some(st) = &state_store {
            st.set_codex_auth_flow(flow.clone());
        }
        Arc::new(Self {
            config,
            state_store,
            on_authenticated,
            demo_mode,
            timeout,
            command_override,
            terminate_grace,
            inner: Arc::new(Mutex::new(AuthInner {
                flow,
                session_seq: 0,
                ready_signaled: false,
                ready_notify: Arc::new(Notify::new()),
                child: None,
                monitor_task: None,
            })),
        })
    }

    fn sync_store(&self, flow: &CodexAuthFlowState) {
        if let Some(st) = &self.state_store {
            st.set_codex_auth_flow(flow.clone());
        }
    }

    pub async fn snapshot(&self) -> CodexAuthFlowState {
        self.inner.lock().await.flow.clone()
    }

    pub async fn start(self: &Arc<Self>, wait_timeout: Duration) -> CodexAuthFlowState {
        let (wait_notify, should_wait) = {
            let mut g = self.inner.lock().await;
            if g.flow.status == "starting" || g.flow.status == "awaiting_user" {
                let notify = Arc::clone(&g.ready_notify);
                let need_wait = g.flow.status == "starting" && !g.ready_signaled && !wait_timeout.is_zero();
                (Some(notify), need_wait)
            } else {
                g.session_seq += 1;
                let session_id = g.session_seq;
                g.ready_signaled = false;
                g.ready_notify = Arc::new(Notify::new());
                let notify = Arc::clone(&g.ready_notify);

                if self.demo_mode {
                    let now = iso_utc(None);
                    g.flow = CodexAuthFlowState {
                        status: "awaiting_user".to_string(),
                        verification_url: Some(DEMO_VERIFICATION_URL.to_string()),
                        user_code: Some(DEMO_USER_CODE.to_string()),
                        started_at: Some(now.clone()),
                        updated_at: Some(now),
                        error: None,
                    };
                    g.ready_signaled = true;
                    notify.notify_waiters();
                    self.sync_store(&g.flow);
                    let this = Arc::clone(self);
                    g.monitor_task = Some(tokio::spawn(async move {
                        this.demo_timeout_watcher(session_id).await;
                    }));
                    return g.flow.clone();
                }

                let cmd = match &self.command_override {
                    Some(override_cmd) => override_cmd.clone(),
                    None => {
                        if find_binary_in_path(&self.config.bin_path).is_none() {
                            let now = iso_utc(None);
                            g.flow = CodexAuthFlowState {
                                status: "failed".to_string(),
                                verification_url: None,
                                user_code: None,
                                started_at: Some(now.clone()),
                                updated_at: Some(now),
                                error: Some(format!("CLI '{}' не найден в PATH.", self.config.bin_path)),
                            };
                            g.ready_signaled = true;
                            notify.notify_waiters();
                            self.sync_store(&g.flow);
                            return g.flow.clone();
                        }
                        vec![
                            self.config.bin_path.clone(),
                            "login".to_string(),
                            "--device-auth".to_string(),
                        ]
                    }
                };

                if let Err(err) = std::fs::create_dir_all(&self.config.codex_home) {
                    let now = iso_utc(None);
                    g.flow = CodexAuthFlowState {
                        status: "failed".to_string(),
                        verification_url: None,
                        user_code: None,
                        started_at: Some(now.clone()),
                        updated_at: Some(now),
                        error: Some(sanitize_safe_error(&format!("Не удалось подготовить CODEX_HOME: {err}"), 200)),
                    };
                    g.ready_signaled = true;
                    notify.notify_waiters();
                    self.sync_store(&g.flow);
                    return g.flow.clone();
                }

                let now = iso_utc(None);
                g.flow = CodexAuthFlowState {
                    status: "starting".to_string(),
                    verification_url: None,
                    user_code: None,
                    started_at: Some(now.clone()),
                    updated_at: Some(now),
                    error: None,
                };
                self.sync_store(&g.flow);

                let mut proc_cmd = Command::new(&cmd[0]);
                proc_cmd
                    .args(&cmd[1..])
                    .env("CODEX_HOME", &self.config.codex_home)
                    .env("NO_COLOR", "1")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());

                let mut child = match proc_cmd.spawn() {
                    Ok(c) => c,
                    Err(err) => {
                        g.flow.status = "failed".to_string();
                        g.flow.updated_at = Some(iso_utc(None));
                        g.flow.error = Some(sanitize_safe_error(
                            &format!("Не удалось запустить вход Codex: {err}"),
                            200,
                        ));
                        g.ready_signaled = true;
                        notify.notify_waiters();
                        self.sync_store(&g.flow);
                        return g.flow.clone();
                    }
                };

                let stdout = child.stdout.take();
                let stderr = child.stderr.take();
                let shared_child = Arc::new(Mutex::new(child));
                g.child = Some(Arc::clone(&shared_child));

                info!(
                    "Started Codex device auth session={session_id} (CODEX_HOME={})",
                    self.config.codex_home.display()
                );

                let this = Arc::clone(self);
                g.monitor_task = Some(tokio::spawn(async move {
                    this.monitor_process(shared_child, stdout, stderr, session_id)
                        .await;
                }));
                (Some(notify), !wait_timeout.is_zero())
            }
        };

        if should_wait {
            if let Some(notify) = wait_notify {
                let already = { self.inner.lock().await.ready_signaled };
                if !already {
                    let _ = tokio::time::timeout(wait_timeout, notify.notified()).await;
                }
            }
        }
        self.snapshot().await
    }

    pub async fn cancel(&self) -> CodexAuthFlowState {
        let (child, task) = {
            let mut g = self.inner.lock().await;
            if g.flow.status != "starting" && g.flow.status != "awaiting_user" {
                return g.flow.clone();
            }
            g.session_seq += 1;
            let child = g.child.take();
            let task = g.monitor_task.take();
            g.flow.status = "cancelled".to_string();
            g.flow.verification_url = None;
            g.flow.user_code = None;
            g.flow.error = None;
            g.flow.updated_at = Some(iso_utc(None));
            g.ready_signaled = true;
            g.ready_notify.notify_waiters();
            self.sync_store(&g.flow);
            (child, task)
        };
        self.cleanup_resources(child, task).await;
        info!("Cancelled active Codex device auth flow.");
        self.snapshot().await
    }

    pub async fn shutdown(&self) {
        let (child, task) = {
            let mut g = self.inner.lock().await;
            g.session_seq += 1;
            let child = g.child.take();
            let task = g.monitor_task.take();
            if g.flow.status == "starting" || g.flow.status == "awaiting_user" {
                g.flow.status = "cancelled".to_string();
                g.flow.verification_url = None;
                g.flow.user_code = None;
                g.flow.updated_at = Some(iso_utc(None));
                self.sync_store(&g.flow);
            }
            g.ready_signaled = true;
            g.ready_notify.notify_waiters();
            (child, task)
        };
        self.cleanup_resources(child, task).await;
    }

    async fn cleanup_resources(
        &self,
        child: Option<Arc<Mutex<Child>>>,
        task: Option<JoinHandle<()>>,
    ) {
        // Abort monitor task first so it cannot contend on `child` mutex.
        if let Some(t) = task {
            t.abort();
            let _ = t.await;
        }
        if let Some(ch) = child {
            let mut guard = ch.lock().await;
            terminate_child(&mut guard, self.terminate_grace).await;
        }
    }

    async fn demo_timeout_watcher(self: Arc<Self>, session_id: u64) {
        tokio::time::sleep(self.timeout).await;
        let mut g = self.inner.lock().await;
        if session_id != g.session_seq || g.flow.status != "awaiting_user" {
            return;
        }
        g.flow.status = "failed".to_string();
        g.flow.verification_url = None;
        g.flow.user_code = None;
        g.flow.error = Some("Время ожидания входа истекло. Попробуйте снова.".to_string());
        g.flow.updated_at = Some(iso_utc(None));
        g.ready_signaled = true;
        g.ready_notify.notify_waiters();
        self.sync_store(&g.flow);
    }

    async fn monitor_process(
        self: Arc<Self>,
        child: Arc<Mutex<Child>>,
        stdout: Option<tokio::process::ChildStdout>,
        stderr: Option<tokio::process::ChildStderr>,
        session_id: u64,
    ) {
        let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::channel::<String>(64);

        let spawn_reader = |mut stream: Box<dyn tokio::io::AsyncRead + Unpin + Send>,
                            tx: tokio::sync::mpsc::Sender<String>| {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let txt = String::from_utf8_lossy(&buf[..n]).to_string();
                    if tx.send(txt).await.is_err() {
                        break;
                    }
                }
            })
        };

        struct AbortOnDrop(Vec<JoinHandle<()>>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                for h in self.0.drain(..) {
                    h.abort();
                }
            }
        }

        let mut reader_handles = AbortOnDrop(Vec::new());
        if let Some(out) = stdout {
            reader_handles
                .0
                .push(spawn_reader(Box::new(out), chunk_tx.clone()));
        }
        if let Some(err) = stderr {
            reader_handles
                .0
                .push(spawn_reader(Box::new(err), chunk_tx.clone()));
        }
        drop(chunk_tx);

        let stream_and_wait = async {
            let mut buffer = String::new();
            let mut last_line = String::new();

            while let Some(raw_chunk) = chunk_rx.recv().await {
                let decoded = strip_ansi(&raw_chunk);
                if decoded.is_empty() {
                    continue;
                }
                buffer.push_str(&decoded);
                if buffer.len() > 8192 {
                    let keep_from = buffer.len() - 8192;
                    let valid_start = buffer.ceil_char_boundary(keep_from);
                    buffer = buffer[valid_start..].to_string();
                }
                for line in decoded.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        last_line = trimmed.to_string();
                    }
                }

                let url = extract_verification_url(&buffer);
                let code = extract_user_code(&buffer);
                let mut g = self.inner.lock().await;
                if session_id != g.session_seq
                    || (g.flow.status != "starting" && g.flow.status != "awaiting_user")
                {
                    return (None, last_line);
                }
                let mut changed = false;
                if let Some(u) = url {
                    if g.flow.verification_url.as_deref() != Some(u.as_str()) {
                        g.flow.verification_url = Some(u);
                        changed = true;
                    }
                }
                if let Some(c) = code {
                    if g.flow.user_code.as_deref() != Some(c.as_str()) {
                        g.flow.user_code = Some(c);
                        changed = true;
                    }
                }
                if g.flow.verification_url.is_some()
                    && g.flow.user_code.is_some()
                    && g.flow.status == "starting"
                {
                    g.flow.status = "awaiting_user".to_string();
                    changed = true;
                    g.ready_signaled = true;
                    g.ready_notify.notify_waiters();
                }
                if changed {
                    g.flow.updated_at = Some(iso_utc(None));
                    self.sync_store(&g.flow);
                }
            }

            // Poll with try_wait so `Mutex<Child>` is never held across an indefinite await.
            let status = loop {
                {
                    let mut ch = child.lock().await;
                    match ch.try_wait() {
                        Ok(Some(st)) => break st.code(),
                        Ok(None) => {}
                        Err(_) => break None,
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            };
            (status, last_line)
        };

        let result = tokio::time::timeout(self.timeout, stream_and_wait).await;
        drop(reader_handles);

        let (exit_code, last_error_line) = match result {
            Ok((code, line)) => (code, line),
            Err(_) => {
                warn!(
                    "Codex device auth session={session_id} timed out after {:?}",
                    self.timeout
                );
                {
                    let mut ch = child.lock().await;
                    terminate_child(&mut ch, self.terminate_grace).await;
                }
                let mut g = self.inner.lock().await;
                g.child = None;
                if session_id == g.session_seq
                    && (g.flow.status == "starting" || g.flow.status == "awaiting_user")
                {
                    g.flow.status = "failed".to_string();
                    g.flow.verification_url = None;
                    g.flow.user_code = None;
                    g.flow.error =
                        Some("Время ожидания входа истекло. Попробуйте снова.".to_string());
                    g.flow.updated_at = Some(iso_utc(None));
                    g.ready_signaled = true;
                    g.ready_notify.notify_waiters();
                    self.sync_store(&g.flow);
                }
                return;
            }
        };

        {
            let mut g = self.inner.lock().await;
            g.child = None;
            if session_id != g.session_seq || g.flow.status == "cancelled" {
                return;
            }
        }

        if exit_code == Some(0) {
            let mut reconnect_ok = true;
            let mut reconnect_error: Option<String> = None;
            if let Some(cb) = &self.on_authenticated {
                if !cb().await {
                    reconnect_ok = false;
                    reconnect_error = Some(
                        "Вход выполнен, но Codex App Server не подтвердил авторизацию.".to_string(),
                    );
                }
            }

            let mut g = self.inner.lock().await;
            if session_id != g.session_seq || g.flow.status == "cancelled" {
                return;
            }
            if reconnect_ok {
                g.flow.status = "authenticated".to_string();
                g.flow.verification_url = None;
                g.flow.user_code = None;
                g.flow.error = None;
                g.flow.updated_at = Some(iso_utc(None));
                if self.on_authenticated.is_none() {
                    if let Some(st) = &self.state_store {
                        st.set_codex_authenticated(true);
                    }
                }
            } else {
                g.flow.status = "failed".to_string();
                g.flow.verification_url = None;
                g.flow.user_code = None;
                g.flow.error = reconnect_error;
                g.flow.updated_at = Some(iso_utc(None));
            }
            g.ready_signaled = true;
            g.ready_notify.notify_waiters();
            self.sync_store(&g.flow);
            return;
        }

        let safe_detail = sanitize_safe_error(&last_error_line, 200);
        let code_num = exit_code.unwrap_or(-1);
        let error_msg = if safe_detail.is_empty() {
            format!("codex login завершился с кодом {code_num}")
        } else {
            safe_detail
        };
        warn!("Codex device auth session={session_id} failed (exit={code_num}): {error_msg}");
        let mut g = self.inner.lock().await;
        if session_id != g.session_seq || g.flow.status == "cancelled" {
            return;
        }
        g.flow.status = "failed".to_string();
        g.flow.verification_url = None;
        g.flow.user_code = None;
        g.flow.error = Some(error_msg);
        g.flow.updated_at = Some(iso_utc(None));
        g.ready_signaled = true;
        g.ready_notify.notify_waiters();
        self.sync_store(&g.flow);
    }
}
