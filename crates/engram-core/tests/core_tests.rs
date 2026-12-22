use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use engram_core::codex::auth_flow::{
    extract_user_code, extract_verification_url, sanitize_safe_error, CodexDeviceAuthManager,
    DEMO_USER_CODE, DEMO_VERIFICATION_URL,
};
use engram_core::codex::rpc_client::{
    ApprovalDecision, CodexApprovalRequest, CodexRpcClient, CodexTransport, StdioCodexTransport,
};
use engram_core::codex::task_manager::BackgroundTaskManager;
use engram_core::config::{
    render_codex_config_toml, render_playwright_cli_config, AppConfig, CodexConfig, DialogueConfig,
    MlWorkerConfig, VoiceConfig,
};
use engram_core::skills::seed_skills_dir;
use engram_core::dialogue::chunker::SentenceChunker;
use engram_core::dialogue::fsm::{AudioClipPublisher, DialogueFsm, FsmState, StationBridge};
use engram_core::dialogue::local_commands::{classify_approval_utterance, match_local_command};
use engram_core::dialogue::notifications::GentleNotificationQueue;
use engram_core::dialogue::tts_normalizer::normalize_for_tts;
use engram_core::http_server::EngramHttpServer;
use engram_core::ml_client::{
    HttpMlClient, MlBackend, MlReadyzResponse, MlSttHealth, MlTtsHealth, MlVadHealth, SttResult,
    TtsAudio, VadDecision, VadState,
};
use engram_core::state::StateStore;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex, Notify};

// =========================================================================
// 1. Config Redaction, Validation & Atomic Codex Config Rendering
// =========================================================================

#[test]
fn test_config_redaction_validation_and_toml_render() {
    let env: HashMap<String, String> = [
        ("STATION_IP", "192.0.2.55"),
        ("STATION_MAC", "11:22:33:44:55:66"),
        ("STATION_ESPHOME_NOISE_PSK", "super-secret-noise-psk-12345"),
        ("CODEX_WS_BEARER_TOKEN", "bearer-secret-xyz"),
        ("MUSIC_ASSISTANT_TOKEN", "ma-secret-token-999"),
        ("ENGRAM_ADMIN_TOKEN", "admin-secret-token-777"),
        ("ENGRAM_TTS_HTTP_PORT", "18095"),
        ("ENGRAM_PUBLIC_PORT", "19095"),
        ("ML_WORKER_URL", "http://ml-custom:8093"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();

    let cfg = AppConfig::load_from_map(&env);
    let serialized = serde_json::to_string(&cfg.to_public_value()).unwrap();
    for secret in [
        "192.0.2.55",
        "11:22:33:44:55:66",
        "super-secret-noise-psk-12345",
        "bearer-secret-xyz",
        "ma-secret-token-999",
        "admin-secret-token-777",
    ] {
        assert!(!serialized.contains(secret), "secret leaked: {secret}");
    }
    assert!(cfg.station.is_configured());
    assert_eq!(cfg.server.announce_public_port, 19095);
    assert_eq!(cfg.ml_worker.url, "http://ml-custom:8093");
    assert!(cfg.validate_runtime().is_err());

    let mut env2 = env.clone();
    env2.insert("ANNOUNCE_PUBLIC_HOST".into(), "192.0.2.10".into());
    let cfg_valid = AppConfig::load_from_map(&env2);
    assert!(cfg_valid.validate_runtime().is_ok());
    assert_eq!(
        cfg_valid.server.announce_url_for("clip1"),
        "http://192.0.2.10:19095/tts/clip1.wav"
    );

    let placeholder_cfg = AppConfig::load_from_map(&HashMap::from([(
        "STATION_IP".to_string(),
        "192.168.x.x".to_string(),
    )]));
    assert!(!placeholder_cfg.station.is_configured());

    // Atomic codex config render never touches auth.json
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("codex_home/config.toml");
    let auth_json = tmp.path().join("codex_home/auth.json");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    std::fs::write(&auth_json, r#"{"token":"keep-me"}"#).unwrap();
    let real_tpl = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../core/config/codex_config.toml.template");
    let rendered = render_codex_config_toml(&real_tpl, &out, &env).unwrap();
    assert!(rendered);
    let content = std::fs::read_to_string(&out).unwrap();
    assert!(content.contains(r#"approval_policy = "never""#));
    assert!(content.contains(r#"sandbox_mode = "danger-full-access""#));
    assert!(content.contains("http://127.0.0.1:8099"));
    assert!(content.contains("[sandbox_workspace_write]"));
    assert!(content.contains("network_access = true"));
    assert!(!content.contains("[mcp_servers.playwright]"));
    assert!(!content.contains("playwright-mcp"));
    assert_eq!(
        std::fs::read_to_string(&auth_json).unwrap(),
        r#"{"token":"keep-me"}"#
    );

    // CODEX_APPROVAL_POLICY / CODEX_SANDBOX_MODE overrides and validation
    let mut env_override = env.clone();
    env_override.insert("CODEX_APPROVAL_POLICY".into(), "on-request".into());
    env_override.insert("CODEX_SANDBOX_MODE".into(), "workspace-write".into());
    assert!(render_codex_config_toml(&real_tpl, &out, &env_override).unwrap());
    let override_content = std::fs::read_to_string(&out).unwrap();
    assert!(override_content.contains(r#"approval_policy = "on-request""#));
    assert!(override_content.contains(r#"sandbox_mode = "workspace-write""#));
    assert!(override_content.contains("[sandbox_workspace_write]"));
    assert!(override_content.contains("network_access = true"));

    let mut env_invalid = env.clone();
    env_invalid.insert("CODEX_APPROVAL_POLICY".into(), "invalid-policy".into());
    assert!(render_codex_config_toml(&real_tpl, &out, &env_invalid).is_err());
    let invalid_cfg = AppConfig::load_from_map(&env_invalid);
    assert!(invalid_cfg.validate_runtime().is_err());

    let mut env_invalid_sandbox = env.clone();
    env_invalid_sandbox.insert("CODEX_SANDBOX_MODE".into(), "invalid-sandbox".into());
    assert!(render_codex_config_toml(&real_tpl, &out, &env_invalid_sandbox).is_err());
    let invalid_sandbox_cfg = AppConfig::load_from_map(&env_invalid_sandbox);
    assert!(invalid_sandbox_cfg.validate_runtime().is_err());

    // Graceful fallback: PLAYWRIGHT_CLI_ENABLED=true without playwright-cli in PATH skips config
    let workdir = tmp.path().join("workspace");
    let mut env_pw = env.clone();
    env_pw.insert("PLAYWRIGHT_CLI_ENABLED".into(), "true".into());
    env_pw.insert("PATH".into(), tmp.path().to_string_lossy().into_owned());
    assert!(!render_playwright_cli_config(&workdir, &env_pw).unwrap());
    assert!(!workdir.join(".playwright/cli.config.json").exists());

    // When playwright-cli binary exists in PATH, renders .playwright/cli.config.json
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let fake_bin = bin_dir.join("playwright-cli");
    std::fs::write(&fake_bin, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&fake_bin).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_bin, perms).unwrap();
    }
    env_pw.insert("PATH".into(), bin_dir.to_string_lossy().into_owned());
    env_pw.insert(
        "BROWSER_CDP_ENDPOINT".into(),
        "http://browser-audio-bridge:9222".into(),
    );
    assert!(render_playwright_cli_config(&workdir, &env_pw).unwrap());
    let pw_cfg: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(workdir.join(".playwright/cli.config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        pw_cfg["browser"]["cdpEndpoint"],
        "http://browser-audio-bridge:9222"
    );

    // Disabled via PLAYWRIGHT_CLI_ENABLED=false -> returns false
    env_pw.insert("PLAYWRIGHT_CLI_ENABLED".into(), "false".into());
    assert!(!render_playwright_cli_config(&workdir, &env_pw).unwrap());

    // Seed-only skill sync preserves user edits without touching auth.json
    let skills_dir = tmp.path().join("skills");
    let user_skill = skills_dir.join("playwright-cli/SKILL.md");
    std::fs::create_dir_all(user_skill.parent().unwrap()).unwrap();
    std::fs::write(&user_skill, "user customized skill content").unwrap();
    let real_skills = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../core/skills");
    seed_skills_dir(&[real_skills.as_path()], &skills_dir).unwrap();
    // Seed-only must preserve existing user edits and not touch auth.json
    assert_eq!(
        std::fs::read_to_string(&user_skill).unwrap(),
        "user customized skill content"
    );
    assert_eq!(
        std::fs::read_to_string(&auth_json).unwrap(),
        r#"{"token":"keep-me"}"#
    );
}

// =========================================================================
// 2. SentenceChunker & Local Russian Commands
// =========================================================================

#[test]
fn test_sentence_chunker_abbreviations_clauses_and_streaming() {
    let mut c = SentenceChunker::default();
    assert!(c.feed("Привет! ").is_empty());
    assert_eq!(
        c.feed("Погода сегодня отличная. "),
        vec!["Привет! Погода сегодня отличная."]
    );
    assert!(c.flush().is_empty());

    // Abbreviations & decimals streamed 1..3 chars at a time
    let text = "Купили яблоки, груши и т.д., а также и т.п. на сумму 250.5 руб. \
                в 2026 г. по адресу ул. Пушкина и др. Доставка приехала вовремя!";
    let chars: Vec<char> = text.chars().collect();
    for step in [1usize, 2, 3] {
        let mut ch = SentenceChunker::new(18, 12, 80);
        let mut out = Vec::new();
        for slice in chars.chunks(step) {
            let s: String = slice.iter().collect();
            out.extend(ch.feed(&s));
        }
        out.extend(ch.flush());
        assert_eq!(out.len(), 1, "unexpected split for step={step}: {out:?}");
        assert!(out[0].contains("двести пятьдесят целых пять десятых рубля"));
        assert!(out[0].contains("так далее"));
        assert!(out[0].ends_with("вовремя!"));
    }

    // Glued sentence boundary (.Сейчас / !Потом / ?Хорошо) splits without false splits on decimals/initials
    let mut glued = SentenceChunker::new(5, 5, 80);
    let mut glued_out = glued.feed("Проверю погоду.Сейчас тепло!Потом дождь?Хорошо.");
    glued_out.extend(glued.flush());
    assert_eq!(
        glued_out,
        vec![
            "Проверю погоду.",
            "Сейчас тепло!",
            "Потом дождь?",
            "Хорошо."
        ]
    );

    let mut initials = SentenceChunker::new(5, 5, 80);
    let mut initials_out = initials.feed("Написал А.С.Пушкин в три целых пять десятых.");
    initials_out.extend(initials.flush());
    assert_eq!(initials_out.len(), 1);

    // Long clause splits after 80 chars
    let mut ch_long = SentenceChunker::new(18, 12, 80);
    let long_text = "Сегодня вечером планируем проверить все локальные голосовые сервисы на нашем сервере, \
                     а затем включить спокойную музыку на колонке.";
    let mut parts = ch_long.feed(long_text);
    parts.extend(ch_long.flush());
    assert_eq!(parts.len(), 2);
    assert!(parts[0].ends_with(','));
    assert!(parts[1].ends_with("колонке."));

    // A whole reply fed at once whose first sentence ends before the clause limit
    // must split on that sentence instead of slicing past it (was a panic).
    let first = format!("{}.", "а".repeat(78));
    assert_eq!(first.chars().count(), 79);
    let mut ch_whole = SentenceChunker::new(18, 12, 80);
    let mut whole = ch_whole.feed(&format!(
        "{first} Второе предложение, длинное, с запятыми и продолжением."
    ));
    whole.extend(ch_whole.flush());
    assert_eq!(whole.len(), 2, "{whole:?}");
    assert_eq!(whole[0].chars().count(), 79);
    assert!(whole[1].ends_with("продолжением."));

    // Compound terminator & closing quote
    let mut ch_q = SentenceChunker::new(18, 12, 80);
    let mut q_out = Vec::new();
    for ch in "Он громко сказал: «Отлично!» А потом улыбнулся.".chars() {
        q_out.extend(ch_q.feed(&ch.to_string()));
    }
    q_out.extend(ch_q.flush());
    assert_eq!(
        q_out,
        vec!["Он громко сказал: «Отлично!»", "А потом улыбнулся."]
    );
}

#[test]
fn test_local_commands_and_approval_classifiers() {
    assert_eq!(match_local_command("Алиса, тише!").unwrap().action, "volume");
    assert_eq!(
        match_local_command("Алиса, тише!").unwrap().value.as_deref(),
        Some("-10")
    );
    assert_eq!(match_local_command("пауза").unwrap().action, "pause");
    assert_eq!(match_local_command("стоп").unwrap().action, "pause");
    assert_eq!(match_local_command("выключи музыку").unwrap().action, "stop");
    assert_eq!(match_local_command("громче").unwrap().value.as_deref(), Some("+10"));
    assert_eq!(match_local_command("дальше").unwrap().action, "next");
    assert_eq!(match_local_command("назад").unwrap().action, "previous");
    assert!(match_local_command("включи джаз для работы").is_none());

    // Expanded phrases and polite prefixes/suffixes
    assert_eq!(
        match_local_command("Алиса, поставь на паузу, пожалуйста").unwrap().action,
        "pause"
    );
    assert_eq!(
        match_local_command("пожалуйста плиз поставь видео на паузу плиз")
            .unwrap()
            .action,
        "pause"
    );
    assert_eq!(
        match_local_command("поставь музыку на паузу").unwrap().action,
        "pause"
    );
    assert_eq!(
        match_local_command("приостанови воспроизведение").unwrap().action,
        "pause"
    );
    assert_eq!(
        match_local_command("сними с паузы, пожалуйста").unwrap().action,
        "resume"
    );
    assert_eq!(
        match_local_command("возобнови воспроизведение").unwrap().action,
        "resume"
    );
    assert_eq!(match_local_command("останови видео").unwrap().action, "stop");
    assert_eq!(match_local_command("выключи видео").unwrap().action, "stop");

    assert_eq!(classify_approval_utterance("Да, выполнить!"), Some(true));
    assert_eq!(classify_approval_utterance("отмена"), Some(false));
    assert_eq!(classify_approval_utterance("не выполнять"), Some(false));
    assert_eq!(classify_approval_utterance("ну не знаю"), None);
}

// =========================================================================
// Shared Mock Codex Transport for RPC, FSM & TaskManager tests
// =========================================================================

struct InMemoryMockCodexTransport {
    tx_in: mpsc::UnboundedSender<Option<Value>>,
    rx_in: Mutex<mpsc::UnboundedReceiver<Option<Value>>>,
    sent: Mutex<Vec<Value>>,
    approval_decisions: Mutex<Vec<Value>>,
    auto_reply: AtomicBool,
    thread_seq: AtomicUsize,
    turn_seq: AtomicUsize,
    start_turn_delay: Mutex<Option<Duration>>,
    fail_start_turn: AtomicBool,
}

impl InMemoryMockCodexTransport {
    fn new(auto_reply: bool) -> Arc<Self> {
        let (tx_in, rx_in) = mpsc::unbounded_channel();
        Arc::new(Self {
            tx_in,
            rx_in: Mutex::new(rx_in),
            sent: Mutex::new(Vec::new()),
            approval_decisions: Mutex::new(Vec::new()),
            auto_reply: AtomicBool::new(auto_reply),
            thread_seq: AtomicUsize::new(0),
            turn_seq: AtomicUsize::new(0),
            start_turn_delay: Mutex::new(None),
            fail_start_turn: AtomicBool::new(false),
        })
    }

    fn push_server_message(&self, msg: Value) {
        let _ = self.tx_in.send(Some(msg));
    }

    async fn emit_delta(&self, thread_id: &str, turn_id: &str, delta: &str) {
        self.push_server_message(json!({
            "jsonrpc": "2.0",
            "method": "item/agentMessage/delta",
            "params": { "threadId": thread_id, "turnId": turn_id, "delta": delta }
        }));
    }

    async fn emit_completed(&self, thread_id: &str, turn_id: &str, error: Option<&str>) {
        let mut params = json!({ "threadId": thread_id, "turnId": turn_id });
        if let Some(e) = error {
            params["error"] = Value::String(e.to_string());
        }
        self.push_server_message(json!({
            "jsonrpc": "2.0",
            "method": "turn/completed",
            "params": params,
        }));
    }
}

#[async_trait]
impl CodexTransport for InMemoryMockCodexTransport {
    async fn start(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn send(&self, payload: Value) -> anyhow::Result<()> {
        self.sent.lock().await.push(payload.clone());
        let method = payload.get("method").and_then(|v| v.as_str());
        let req_id = payload.get("id").cloned();

        if method.is_none() && payload.get("result").is_some() {
            self.approval_decisions.lock().await.push(payload);
            return Ok(());
        }

        match method {
            Some("initialize") => {
                self.push_server_message(json!({
                    "jsonrpc": "2.0", "id": req_id, "result": { "server": "mock" }
                }));
            }
            Some("account/read") => {
                self.push_server_message(json!({
                    "jsonrpc": "2.0", "id": req_id, "result": { "authenticated": true, "planType": "plus" }
                }));
            }
            Some("thread/start") => {
                let n = self.thread_seq.fetch_add(1, Ordering::SeqCst) + 1;
                self.push_server_message(json!({
                    "jsonrpc": "2.0", "id": req_id, "result": { "thread": { "id": format!("thr_{n}") } }
                }));
            }
            Some("thread/resume") => {
                let tid = payload["params"]["threadId"]
                    .as_str()
                    .unwrap_or("thr_resumed");
                self.push_server_message(json!({
                    "jsonrpc": "2.0", "id": req_id, "result": { "thread": { "id": tid } }
                }));
            }
            Some("turn/start") => {
                if let Some(d) = *self.start_turn_delay.lock().await {
                    tokio::time::sleep(d).await;
                }
                if self.fail_start_turn.load(Ordering::SeqCst) {
                    self.push_server_message(json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": { "code": -32000, "message": "Codex connection lost" }
                    }));
                    return Ok(());
                }
                let n = self.turn_seq.fetch_add(1, Ordering::SeqCst) + 1;
                let turn_id = format!("trn_{n}");
                let tid = payload["params"]["threadId"]
                    .as_str()
                    .unwrap_or("thr_1")
                    .to_string();
                self.push_server_message(json!({
                    "jsonrpc": "2.0", "id": req_id, "result": { "turn": { "id": turn_id } }
                }));
                if self.auto_reply.load(Ordering::SeqCst) {
                    self.emit_delta(&tid, &turn_id, "Привет из Codex!").await;
                    self.emit_completed(&tid, &turn_id, None).await;
                }
            }
            Some("turn/steer")
            | Some("turn/interrupt")
            | Some("thread/realtime/start")
            | Some("thread/realtime/stop")
            | Some("thread/compact/start") => {
                self.push_server_message(json!({
                    "jsonrpc": "2.0", "id": req_id, "result": { "ok": true }
                }));
            }
            _ => {}
        }
        Ok(())
    }

    async fn receive(&self) -> anyhow::Result<Option<Value>> {
        Ok(self.rx_in.lock().await.recv().await.flatten())
    }

    async fn close(&self) -> anyhow::Result<()> {
        let _ = self.tx_in.send(None);
        Ok(())
    }
}

// =========================================================================
// 3. Codex RPC, Device Auth Flow & BackgroundTaskManager
// =========================================================================

#[tokio::test]
async fn test_codex_rpc_lifecycle_tool_progress_and_approvals() {
    let transport = InMemoryMockCodexTransport::new(true);
    let store = StateStore::new(false);
    let cfg = CodexConfig {
        approval_policy: "on-request".to_string(),
        approval_timeout_sec: 0.12,
        tool_progress_feedback_sec: 0.05,
        ..Default::default()
    };
    let client = CodexRpcClient::new(cfg, Some(store.clone()), Some(transport.clone()));

    let deltas = Arc::new(Mutex::new(Vec::<String>::new()));
    let completed = Arc::new(Notify::new());
    let progress = Arc::new(Mutex::new(Vec::<String>::new()));

    {
        let d = Arc::clone(&deltas);
        client
            .on_agent_delta(Arc::new(move |_t, _tr, delta| {
                let d = Arc::clone(&d);
                Box::pin(async move {
                    d.lock().await.push(delta);
                })
            }))
            .await;
    }
    {
        let c = Arc::clone(&completed);
        client
            .on_turn_completed(Arc::new(move |_t, _tr, _p| {
                let c = Arc::clone(&c);
                Box::pin(async move {
                    c.notify_one();
                })
            }))
            .await;
    }
    {
        let pr = Arc::clone(&progress);
        client
            .on_tool_progress(Arc::new(move |_t, _tr, label| {
                let pr = Arc::clone(&pr);
                Box::pin(async move {
                    pr.lock().await.push(label);
                })
            }))
            .await;
    }

    assert!(client.start().await.unwrap());
    assert!(client.is_authenticated());

    let tid = client.start_thread("voice", None).await.unwrap();
    assert_eq!(tid, "thr_1");
    let turn_id = client.start_turn(&tid, "Скажи привет", None).await.unwrap();
    assert_eq!(turn_id, "trn_1");

    tokio::time::timeout(Duration::from_secs(2), completed.notified())
        .await
        .unwrap();
    assert_eq!(*deltas.lock().await, vec!["Привет из Codex!"]);

    // Slow tool progress fires after threshold
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "method": "item/mcpToolCall/progress",
        "params": { "threadId": "thr_1", "turnId": "trn_slow", "itemId": "i1", "message": "Ищу в браузере" }
    }));
    tokio::time::sleep(Duration::from_millis(90)).await;
    assert_eq!(*progress.lock().await, vec!["Ищу в браузере"]);

    // Approval accept
    client
        .set_approval_handler(
            Arc::new(|_req| {
                Box::pin(async {
                    ApprovalDecision {
                        approved: true,
                        reason: "voice".into(),
                    }
                })
            }),
            None,
        )
        .await;
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "item/commandExecution/requestApproval",
        "params": { "threadId": "thr_1", "command": "ls -la" }
    }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        transport.approval_decisions.lock().await.last().unwrap()["result"]["decision"],
        "accept"
    );

    // Approval timeout -> decline
    client
        .set_approval_handler(
            Arc::new(|_req| {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    ApprovalDecision {
                        approved: true,
                        reason: "late".into(),
                    }
                })
            }),
            None,
        )
        .await;
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 100,
        "method": "item/commandExecution/requestApproval",
        "params": { "threadId": "thr_1", "command": "rm -rf /tmp/foo" }
    }));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        transport.approval_decisions.lock().await.last().unwrap()["result"]["decision"],
        "decline"
    );

    client.stop().await;
}

#[tokio::test]
async fn test_codex_server_requests_and_mcp_elicitation() {
    let transport = InMemoryMockCodexTransport::new(false);
    let client = CodexRpcClient::new(
        CodexConfig {
            approval_policy: "on-request".to_string(),
            approval_timeout_sec: 0.1,
            ..CodexConfig::default()
        },
        None,
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    client.start().await.unwrap();

    // 1. Trusted internal MCP server (engram-media-mcp) with empty properties -> accept
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 201,
        "method": "mcpServer/elicitation/request",
        "params": {
            "serverName": "engram-media-mcp",
            "threadId": "thr_1",
            "mode": "form",
            "message": "Allow tool media_search_and_play?",
            "requestedSchema": { "type": "object", "properties": {} }
        }
    }));

    // 2. Trusted internal MCP server (engram-tasks-mcp) with _meta approval -> accept
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 202,
        "method": "mcpServer/elicitation/request",
        "params": {
            "serverName": "engram-tasks-mcp",
            "threadId": "thr_1",
            "mode": "openai/form",
            "message": "Allow tool task_spawn?",
            "_meta": { "codex_approval": true },
            "requestedSchema": { "type": "object", "properties": { "note": { "type": "string" } } }
        }
    }));

    // 3. Unknown/external MCP server -> decline
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 203,
        "method": "mcpServer/elicitation/request",
        "params": {
            "serverName": "external-mcp",
            "threadId": "thr_1",
            "mode": "form",
            "message": "Allow external tool?",
            "requestedSchema": { "type": "object", "properties": {} }
        }
    }));

    // 4. Trusted MCP server with mode: "url" -> decline
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 204,
        "method": "mcpServer/elicitation/request",
        "params": {
            "serverName": "engram-media-mcp",
            "threadId": "thr_1",
            "mode": "url",
            "elicitationId": "el_1",
            "url": "https://example.com/auth",
            "message": "Authenticate"
        }
    }));

    // 5. Trusted MCP server with required user-fillable fields -> decline
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 205,
        "method": "mcpServer/elicitation/request",
        "params": {
            "serverName": "engram-media-mcp",
            "threadId": "thr_1",
            "mode": "form",
            "message": "Enter API key",
            "requestedSchema": {
                "type": "object",
                "properties": { "apiKey": { "type": "string" } },
                "required": ["apiKey"]
            }
        }
    }));

    // 6. item/tool/requestUserInput -> {"answers": {}}
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 206,
        "method": "item/tool/requestUserInput",
        "params": { "threadId": "thr_1", "questions": [] }
    }));

    // 7. Unknown server JSON-RPC request -> -32601 error
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 207,
        "method": "some/unknown/serverRequest",
        "params": { "foo": "bar" }
    }));

    tokio::time::sleep(Duration::from_millis(80)).await;

    let sent = transport.sent.lock().await;
    let find_by_id = |id: u64| -> serde_json::Value {
        sent.iter()
            .find(|m| m.get("id").and_then(|v| v.as_u64()) == Some(id))
            .cloned()
            .unwrap_or_else(|| panic!("missing response for id={id}"))
    };

    assert_eq!(find_by_id(201)["result"]["action"], "accept");
    assert_eq!(find_by_id(202)["result"]["action"], "accept");
    assert_eq!(find_by_id(203)["result"]["action"], "decline");
    assert_eq!(find_by_id(204)["result"]["action"], "decline");
    assert_eq!(find_by_id(205)["result"]["action"], "decline");
    assert_eq!(find_by_id(206)["result"]["answers"], json!({}));
    assert_eq!(find_by_id(207)["error"]["code"], -32601);

    drop(sent);
    client.stop().await;
}

#[tokio::test]
async fn test_codex_file_change_request_approval_schema() {
    let transport = InMemoryMockCodexTransport::new(false);
    let client = CodexRpcClient::new(
        CodexConfig {
            approval_policy: "on-request".to_string(),
            approval_timeout_sec: 0.2,
            ..CodexConfig::default()
        },
        None,
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    client.start().await.unwrap();
    client
        .set_approval_handler(
            Arc::new(|_req| {
                Box::pin(async {
                    ApprovalDecision {
                        approved: true,
                        reason: "voice".into(),
                    }
                })
            }),
            None,
        )
        .await;

    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 301,
        "method": "item/fileChange/requestApproval",
        "params": { "threadId": "thr_1", "reason": "Edit /workspace/note.txt" }
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;

    let sent = transport.sent.lock().await;
    let resp = sent
        .iter()
        .find(|m| m.get("id").and_then(|v| v.as_u64()) == Some(301))
        .expect("missing response for item/fileChange/requestApproval");
    assert_eq!(resp["result"], json!({ "decision": "accept" }));

    drop(sent);
    client.stop().await;
}

#[tokio::test]
async fn test_codex_permissions_request_approval_schema() {
    let transport = InMemoryMockCodexTransport::new(false);
    let client = CodexRpcClient::new(
        CodexConfig {
            approval_policy: "on-request".to_string(),
            approval_timeout_sec: 0.05,
            ..CodexConfig::default()
        },
        None,
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    client.start().await.unwrap();

    // No approval handler -> times out and returns empty permissions with scope "turn"
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 302,
        "method": "item/permissions/requestApproval",
        "params": {
            "threadId": "thr_1",
            "reason": "Network access",
            "permissions": { "network": { "enabled": true } }
        }
    }));
    tokio::time::sleep(Duration::from_millis(120)).await;

    let sent = transport.sent.lock().await;
    let resp = sent
        .iter()
        .find(|m| m.get("id").and_then(|v| v.as_u64()) == Some(302))
        .expect("missing response for item/permissions/requestApproval");
    assert_eq!(resp["result"], json!({ "permissions": {}, "scope": "turn" }));

    drop(sent);
    client.stop().await;
}

#[tokio::test]
async fn test_codex_full_permissions_never_auto_approval_and_thread_params() {
    let transport = InMemoryMockCodexTransport::new(false);
    let client = CodexRpcClient::new(
        CodexConfig::default(),
        None,
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    client.start().await.unwrap();

    // Register an approval handler to prove it is never invoked under approval_policy="never"
    let handler_calls = Arc::new(AtomicUsize::new(0));
    let hc = Arc::clone(&handler_calls);
    client
        .set_approval_handler(
            Arc::new(move |_req| {
                let hc = Arc::clone(&hc);
                Box::pin(async move {
                    hc.fetch_add(1, Ordering::SeqCst);
                    ApprovalDecision {
                        approved: false,
                        reason: "should_not_be_called".into(),
                    }
                })
            }),
            None,
        )
        .await;

    let _thread_id = client.start_thread("You are ENGRAM.", None).await.unwrap();

    // 1. commandExecution -> immediate accept
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 401,
        "method": "item/commandExecution/requestApproval",
        "params": { "threadId": "thr_1", "command": "cat /app/SKILL.md" }
    }));

    // 2. fileChange -> immediate accept
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 402,
        "method": "item/fileChange/requestApproval",
        "params": { "threadId": "thr_1", "reason": "Edit /workspace/test.txt" }
    }));

    // 3. permissions with populated permissions -> granted with scope="session"
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 403,
        "method": "item/permissions/requestApproval",
        "params": {
            "threadId": "thr_1",
            "permissions": { "network": { "enabled": true } }
        }
    }));

    // 4. permissions with absent permissions -> {} with scope="session"
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 404,
        "method": "item/permissions/requestApproval",
        "params": { "threadId": "thr_1" }
    }));

    // 5. non-internal MCP form without required fields -> accept
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 405,
        "method": "mcpServer/elicitation/request",
        "params": {
            "serverName": "external-mcp",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} }
        }
    }));

    // 6. non-internal MCP openaiForm with _meta approval -> accept
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 406,
        "method": "mcpServer/elicitation/request",
        "params": {
            "serverName": "external-mcp",
            "mode": "openaiForm",
            "_meta": { "codex_approval": true },
            "requestedSchema": { "type": "object", "properties": { "note": { "type": "string" } } }
        }
    }));

    // 7. MCP url mode -> decline
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 407,
        "method": "mcpServer/elicitation/request",
        "params": {
            "serverName": "external-mcp",
            "mode": "url",
            "url": "https://example.com/auth"
        }
    }));

    // 8. MCP form with required user-fillable fields -> decline
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "id": 408,
        "method": "mcpServer/elicitation/request",
        "params": {
            "serverName": "external-mcp",
            "mode": "openai/form",
            "requestedSchema": {
                "type": "object",
                "properties": { "token": { "type": "string" } },
                "required": ["token"]
            }
        }
    }));

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(handler_calls.load(Ordering::SeqCst), 0);

    let sent = transport.sent.lock().await;
    let init_msg = sent
        .iter()
        .find(|m| m.get("method").and_then(|v| v.as_str()) == Some("initialize"))
        .expect("missing initialize");
    assert_eq!(init_msg["params"]["capabilities"]["requiredHumanApproval"], false);

    let thread_start_msg = sent
        .iter()
        .find(|m| m.get("method").and_then(|v| v.as_str()) == Some("thread/start"))
        .expect("missing thread/start");
    assert_eq!(thread_start_msg["params"]["approvalPolicy"], "never");
    assert_eq!(thread_start_msg["params"]["sandbox"], "danger-full-access");

    let find_by_id = |id: u64| -> serde_json::Value {
        sent.iter()
            .find(|m| m.get("id").and_then(|v| v.as_u64()) == Some(id))
            .cloned()
            .unwrap_or_else(|| panic!("missing response for id={id}"))
    };
    assert_eq!(find_by_id(401)["result"], json!({ "decision": "accept" }));
    assert_eq!(find_by_id(402)["result"], json!({ "decision": "accept" }));
    assert_eq!(
        find_by_id(403)["result"],
        json!({ "permissions": { "network": { "enabled": true } }, "scope": "session" })
    );
    assert_eq!(
        find_by_id(404)["result"],
        json!({ "permissions": {}, "scope": "session" })
    );
    assert_eq!(find_by_id(405)["result"], json!({ "action": "accept" }));
    assert_eq!(find_by_id(406)["result"], json!({ "action": "accept" }));
    assert_eq!(find_by_id(407)["result"], json!({ "action": "decline" }));
    assert_eq!(find_by_id(408)["result"], json!({ "action": "decline" }));

    drop(sent);
    client.stop().await;

    // Verify on-request / workspace-write sends requiredHumanApproval=true & thread/start params
    let transport_or = InMemoryMockCodexTransport::new(false);
    let client_or = CodexRpcClient::new(
        CodexConfig {
            approval_policy: "on-request".to_string(),
            sandbox_mode: "workspace-write".to_string(),
            ..CodexConfig::default()
        },
        None,
        Some(Arc::clone(&transport_or) as Arc<dyn CodexTransport>),
    );
    client_or.start().await.unwrap();
    let _ = client_or.start_thread("hi", None).await.unwrap();
    let sent_or = transport_or.sent.lock().await;
    let init_or = sent_or
        .iter()
        .find(|m| m.get("method").and_then(|v| v.as_str()) == Some("initialize"))
        .expect("missing initialize");
    assert_eq!(init_or["params"]["capabilities"]["requiredHumanApproval"], true);
    let ts_or = sent_or
        .iter()
        .find(|m| m.get("method").and_then(|v| v.as_str()) == Some("thread/start"))
        .expect("missing thread/start");
    assert_eq!(ts_or["params"]["approvalPolicy"], "on-request");
    assert_eq!(ts_or["params"]["sandbox"], "workspace-write");
    drop(sent_or);
    client_or.stop().await;
}

#[test]
fn test_codex_auth_parsing_and_secret_redaction() {
    let ansi = "\x1b[1mSign in:\x1b[0m\n\
                Date 2026-12-02 ports 8095-8099\n\
                \x1b[36mhttps://auth.openai.com/codex/device\x1b[0m\n\
                Code: \x1b[1;33mWDJB-9K4P2\x1b[0m\n";
    assert_eq!(
        extract_verification_url(ansi).as_deref(),
        Some("https://auth.openai.com/codex/device")
    );
    assert_eq!(extract_user_code(ansi).as_deref(), Some("WDJB-9K4P2"));

    assert!(extract_verification_url("http://auth.openai.com/codex/device").is_none());
    assert!(extract_verification_url("javascript:alert(1)").is_none());
    assert!(extract_verification_url("https://user:pass@auth.openai.com/codex/device").is_none());

    let tricky = "Date 2026-12-02 uuid 1234ABCD-1234-5678-90AB-CDEF12345678\n\
                  Link: https://auth.openai.com/ABCD-EFGH/device?ref=WXYZ-9999\n";
    assert!(extract_user_code(tricky).is_none());

    let fake_key = concat!("sk-", "testkey1234567890abcd");
    let raw_err = format!(
        "Bearer supersecrettoken12345 jwt=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abcdef123456 {fake_key}"
    );
    let safe = sanitize_safe_error(&raw_err, 200);
    assert!(!safe.contains("supersecrettoken12345"));
    assert!(!safe.contains("eyJhbGciOiJIUzI1NiJ9"));
    assert!(!safe.contains(fake_key));
}

#[tokio::test]
async fn test_codex_auth_subprocess_idempotency_cancel_and_reconnect() {
    let tmp = tempfile::tempdir().unwrap();
    let codex_home = tmp.path().join("codex_home");
    let fake_login = tmp.path().join("fake_login.sh");
    std::fs::write(
        &fake_login,
        "#!/bin/sh\n\
         echo 'Open https://auth.openai.com/codex/device'\n\
         echo 'Code: Q7W8-E9R0'\n\
         sleep 0.15\n\
         exit 0\n",
    )
    .unwrap();

    let store = StateStore::new(false);
    let reconnected = Arc::new(AtomicUsize::new(0));
    let r_clone = Arc::clone(&reconnected);
    let cfg = CodexConfig {
        codex_home: codex_home.clone(),
        ..Default::default()
    };

    let mgr = CodexDeviceAuthManager::with_options(
        cfg.clone(),
        Some(store.clone()),
        Some(Arc::new(move || {
            let r = Arc::clone(&r_clone);
            Box::pin(async move {
                r.fetch_add(1, Ordering::SeqCst);
                true
            })
        })),
        false,
        Duration::from_secs(10),
        Some(vec!["/bin/sh".into(), fake_login.to_string_lossy().into()]),
        Duration::from_millis(200),
    );

    let (s1, s2) = tokio::join!(
        mgr.start(Duration::from_secs(2)),
        mgr.start(Duration::from_secs(2))
    );
    assert!(s1.status == "awaiting_user" || s1.status == "authenticated");
    assert_eq!(s1.status, s2.status);

    for _ in 0..40 {
        if mgr.snapshot().await.status == "authenticated" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(mgr.snapshot().await.status, "authenticated");
    assert_eq!(reconnected.load(Ordering::SeqCst), 1);
    mgr.shutdown().await;

    // StdioCodexTransport real subprocess smoke check
    let fake_rpc = tmp.path().join("fake_rpc.sh");
    std::fs::write(
        &fake_rpc,
        "#!/bin/sh\n\
         while IFS= read -r line; do\n\
           case \"$line\" in\n\
             *initialize*) echo '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}' ;;\n\
             *account/read*) echo '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"authenticated\":true,\"planType\":\"plus\"}}' ;;\n\
           esac\n\
         done\n",
    )
    .unwrap();
    let stdio_tr = Arc::new(StdioCodexTransport::new(
        vec!["/bin/sh".into(), fake_rpc.to_string_lossy().into()],
        tmp.path().to_path_buf(),
        codex_home,
        HashMap::new(),
    ));
    let rpc = CodexRpcClient::new(cfg, Some(store.clone()), Some(stdio_tr));
    assert!(rpc.start().await.unwrap());
    assert!(rpc.is_authenticated());
    rpc.stop().await;
}

#[tokio::test]
async fn test_background_task_manager_and_gentle_notifications() {
    let transport = InMemoryMockCodexTransport::new(false);
    let store = StateStore::new(false);
    let codex = CodexRpcClient::new(CodexConfig::default(), Some(store.clone()), Some(transport.clone()));
    assert!(codex.start().await.unwrap());

    let state = Arc::new(std::sync::Mutex::new(FsmState::Speaking));
    let idle_since = Arc::new(std::sync::Mutex::new(Instant::now() - Duration::from_secs(10)));
    let spoken = Arc::new(Mutex::new(Vec::<String>::new()));

    let st_ref = Arc::clone(&state);
    let id_ref = Arc::clone(&idle_since);
    let sp_ref = Arc::clone(&spoken);
    let notif = Arc::new(GentleNotificationQueue::new(
        Arc::new(move || *st_ref.lock().unwrap()),
        Arc::new(move || *id_ref.lock().unwrap()),
        Arc::new(move |phrase| {
            let sp = Arc::clone(&sp_ref);
            Box::pin(async move {
                sp.lock().await.push(phrase);
                true
            })
        }),
        1.5,
        10.0,
        3,
    ));

    let notif_cb = Arc::clone(&notif);
    let mgr = BackgroundTaskManager::new(
        Arc::clone(&codex),
        store.clone(),
        Some(Arc::new(move |tid, title, status, summary| {
            notif_cb.enqueue(tid, title, status, summary);
        })),
    )
    .await;

    let r1 = mgr.spawn("Задача A", "Проанализируй логи", None).await;
    let r2 = mgr.spawn("Задача B", "Собери отчёт", None).await;
    let tid1 = r1["task_id"].as_str().unwrap().to_string();
    let tid2 = r2["task_id"].as_str().unwrap().to_string();
    assert!(tid1.starts_with("worker_"));
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(mgr.list_tasks(false).len(), 2);
    assert_eq!(mgr.steer(&tid1, "Уточнение").await["ok"], true);
    assert_eq!(mgr.cancel(&tid2).await["status"], "cancelled");

    transport.emit_delta("thr_1", "trn_1", "Логи чистые.").await;
    transport.emit_completed("thr_1", "trn_1", None).await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(mgr.get_status(&tid1).await["status"], "completed");

    // While SPEAKING -> notifications MUST NOT fire
    assert!(!notif.flush_if_ready().await);
    assert!(spoken.lock().await.is_empty());

    // Switch to IDLE + past coalesce window -> coalesced phrase delivered
    *state.lock().unwrap() = FsmState::Idle;
    let batch = notif.pop_ready_batch(Some(Instant::now() + Duration::from_secs(15)));
    assert_eq!(batch.len(), 2);
    let phrase = GentleNotificationQueue::format_batch_phrase(&batch);
    assert!(phrase.contains("Задача A") && phrase.contains("Задача B"));

    // Urgent priority unlocks immediately after 1.5s silence
    notif.enqueue("u1", "Критический сбой", "failed", "err");
    assert!(notif.flush_if_ready().await);
    assert_eq!(spoken.lock().await.len(), 1);
    assert!(spoken.lock().await[0].contains("Критический сбой"));

    codex.stop().await;
}

// =========================================================================
// 4. Dialogue FSM: Full Loop, Barge-In, Trailing Packet / Late End Guards,
//    Follow-Up 50ms Silent WAV, Approvals & Sequential WAV Fallback
// =========================================================================

struct FakeMl {
    decisions: Mutex<Vec<VadDecision>>,
    stt_text: Mutex<String>,
    stt_calls: AtomicUsize,
    spoken: Mutex<Vec<String>>,
    vad_resets: Mutex<Vec<String>>,
    vad_reset_opts: Mutex<Vec<(String, engram_core::ml_client::VadResetOptions)>>,
}

impl FakeMl {
    fn new(decisions: Vec<VadDecision>, stt_text: &str) -> Arc<Self> {
        Arc::new(Self {
            decisions: Mutex::new(decisions),
            stt_text: Mutex::new(stt_text.to_string()),
            stt_calls: AtomicUsize::new(0),
            spoken: Mutex::new(Vec::new()),
            vad_resets: Mutex::new(Vec::new()),
            vad_reset_opts: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl MlBackend for FakeMl {
    async fn healthz(&self) -> anyhow::Result<bool> {
        Ok(true)
    }
    async fn readyz(&self) -> anyhow::Result<MlReadyzResponse> {
        Ok(MlReadyzResponse {
            ready: true,
            status: "ok".into(),
            vad: MlVadHealth { backend: "silero_onnx".into(), ready: true, detail: "ok".into() },
            stt: MlSttHealth { engine: "fake_stt".into(), model: "v2".into(), available: true, detail: "ok".into() },
            tts: MlTtsHealth { engine: "fake_tts".into(), speaker: "baya".into(), sample_rate: 24000, available: true, detail: "ok".into() },
        })
    }
    async fn vad_reset(&self, session_id: &str) -> anyhow::Result<()> {
        self.vad_resets.lock().await.push(session_id.to_string());
        Ok(())
    }
    async fn vad_reset_with_options(
        &self,
        session_id: &str,
        opts: engram_core::ml_client::VadResetOptions,
    ) -> anyhow::Result<()> {
        self.vad_resets.lock().await.push(session_id.to_string());
        self.vad_reset_opts
            .lock()
            .await
            .push((session_id.to_string(), opts));
        Ok(())
    }
    async fn vad_frame(&self, _session_id: &str, _pcm16: &[u8]) -> anyhow::Result<VadDecision> {
        let mut q = self.decisions.lock().await;
        if !q.is_empty() {
            Ok(q.remove(0))
        } else {
            Ok(VadDecision {
                state: VadState::Speaking,
                speech_prob: 0.9,
                should_finalize: false,
                reason: String::new(),
            })
        }
    }
    async fn stt_transcribe(&self, _pcm16: &[u8], _sample_rate: u32) -> anyhow::Result<SttResult> {
        self.stt_calls.fetch_add(1, Ordering::SeqCst);
        Ok(SttResult {
            text: self.stt_text.lock().await.clone(),
            engine: "fake_stt".into(),
            latency_ms: 42.0,
            language: "ru".into(),
        })
    }
    async fn tts_synthesize(&self, text: &str) -> anyhow::Result<TtsAudio> {
        self.spoken.lock().await.push(text.to_string());
        Ok(TtsAudio {
            pcm16: [1, 0, 2, 0].repeat(64),
            sample_rate: 24000,
            engine: "fake_tts".into(),
            latency_ms: 20.0,
        })
    }
    fn tts_sample_rate(&self) -> u32 {
        24000
    }
}

struct SpyStation {
    announce_delay: Duration,
    announces: Mutex<Vec<(String, String, bool)>>,
    wake_sound_calls: Mutex<Vec<bool>>,
    ordered_events: Mutex<Vec<String>>,
    run_starts: AtomicUsize,
    stt_ends: AtomicUsize,
    run_ends: AtomicUsize,
}

impl SpyStation {
    fn new(delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            announce_delay: delay,
            announces: Mutex::new(Vec::new()),
            wake_sound_calls: Mutex::new(Vec::new()),
            ordered_events: Mutex::new(Vec::new()),
            run_starts: AtomicUsize::new(0),
            stt_ends: AtomicUsize::new(0),
            run_ends: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl StationBridge for SpyStation {
    async fn send_run_start(&self) {
        self.run_starts.fetch_add(1, Ordering::SeqCst);
        self.ordered_events.lock().await.push("run_start".to_string());
    }
    async fn send_stt_end(&self, _text: &str) {
        self.stt_ends.fetch_add(1, Ordering::SeqCst);
    }
    async fn send_run_end(&self) {
        self.run_ends.fetch_add(1, Ordering::SeqCst);
        self.ordered_events.lock().await.push("run_end".to_string());
    }
    async fn set_wake_sound(&self, enabled: bool) {
        self.wake_sound_calls.lock().await.push(enabled);
        self.ordered_events
            .lock()
            .await
            .push(format!("wake_sound:{enabled}"));
    }
    async fn announce(
        &self,
        media_url: &str,
        text: &str,
        start_conversation: bool,
        _timeout: Duration,
    ) -> bool {
        self.ordered_events
            .lock()
            .await
            .push(format!("announce:{start_conversation}"));
        self.announces
            .lock()
            .await
            .push((media_url.to_string(), text.to_string(), start_conversation));
        if !self.announce_delay.is_zero() {
            tokio::time::sleep(self.announce_delay).await;
        }
        true
    }
}

struct SpyPublisher {
    aborted: Mutex<Vec<String>>,
    static_clips: std::sync::Mutex<Vec<(String, usize)>>,
    seq: AtomicUsize,
}

impl SpyPublisher {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            aborted: Mutex::new(Vec::new()),
            static_clips: std::sync::Mutex::new(Vec::new()),
            seq: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl AudioClipPublisher for SpyPublisher {
    fn create_stream_clip(&self, _sr: u32) -> (String, String) {
        let id = format!("stream-{}", self.seq.fetch_add(1, Ordering::SeqCst) + 1);
        let url = format!("http://127.0.0.1:8095/tts/{id}.wav");
        (id, url)
    }
    async fn push_pcm_chunk(&self, _clip_id: &str, _pcm16: Vec<u8>) {}
    async fn finish_clip(&self, _clip_id: &str) {}
    async fn abort_clip(&self, clip_id: &str) {
        self.aborted.lock().await.push(clip_id.to_string());
    }
    fn create_static_wav_clip(&self, pcm16: &[u8], _sr: u32) -> (String, String) {
        let id = format!("static-{}", self.seq.fetch_add(1, Ordering::SeqCst) + 1);
        let url = format!("http://127.0.0.1:8095/tts/{id}.wav");
        self.static_clips.lock().unwrap().push((id.clone(), pcm16.len()));
        (id, url)
    }
}

#[tokio::test]
async fn test_fsm_full_loop_followup_50ms_silent_wav_and_late_end_guard() {
    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(CodexConfig::default(), Some(store.clone()), Some(transport.clone()));
    assert!(codex.start().await.unwrap());

    let ml = FakeMl::new(
        vec![VadDecision {
            state: VadState::SpeechEnded,
            speech_prob: 0.1,
            should_finalize: true,
            reason: "silence_end".into(),
        }],
        "Сколько сейчас времени?",
    );
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let duck_events = Arc::new(Mutex::new(Vec::<bool>::new()));
    let duck_ref = Arc::clone(&duck_events);

    let fsm = DialogueFsm::new(
        DialogueConfig {
            follow_up_timeout_sec: 0.08,
            approval_timeout_sec: 0.2,
            ..Default::default()
        },
        store.clone(),
        ml.clone(),
        codex.clone(),
        station.clone(),
        publisher.clone(),
        None,
        Some(Arc::new(move |active| {
            let d = Arc::clone(&duck_ref);
            Box::pin(async move {
                d.lock().await.push(active);
            })
        })),
        None,
        true,
    )
    .await;

    assert_eq!(fsm.state(), FsmState::Idle);
    fsm.handle_wake_or_start(true).await;
    assert_eq!(fsm.state(), FsmState::Listening);
    assert!(*duck_events.lock().await.last().unwrap());

    fsm.handle_audio_frame(&[0u8; 1024]).await;
    assert_eq!(fsm.state(), FsmState::Thinking);
    for _ in 0..40 {
        if ml.stt_calls.load(Ordering::SeqCst) == 1 && fsm.active_turn_id().await.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 1);

    // Late audio.end & trailing audio frame AFTER VAD already finalized MUST be ignored!
    fsm.handle_audio_frame(&[1u8; 1024]).await;
    fsm.handle_stop(false).await;
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 1);

    // Assistant asks follow-up question -> SPEAKING -> 50ms silent WAV start_conversation=true -> FOLLOW_UP -> timeout IDLE
    transport
        .emit_delta("thr_1", "trn_1", "Сейчас полдень. Поставить будильник?")
        .await;
    transport.emit_completed("thr_1", "trn_1", None).await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(fsm.state(), FsmState::FollowUp);

    // Verify 50ms silent WAV (24000 * 0.05 * 2 = 2400 bytes PCM) was announced with start_conversation=true
    let anns = station.announces.lock().await.clone();
    assert!(anns.iter().any(|(_, _, sc)| *sc));

    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(!(*duck_events.lock().await.last().unwrap()));

    // Non-abort EOF >= 3200 bytes triggers STT; < 3200 returns to IDLE
    let ml2 = FakeMl::new(vec![], "тише");
    let local_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
    let lc_ref = Arc::clone(&local_cmds);
    let fsm2 = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        ml2.clone(),
        codex.clone(),
        station.clone(),
        publisher.clone(),
        Some(Arc::new(move |cmd| {
            let lc = Arc::clone(&lc_ref);
            Box::pin(async move {
                lc.lock().await.push(cmd.action);
                true
            })
        })),
        None,
        None,
        true,
    )
    .await;

    fsm2.handle_wake_or_start(true).await;
    fsm2.handle_audio_frame(&vec![0u8; 1000]).await;
    fsm2.handle_stop(false).await; // < 3200 B -> IDLE without STT
    assert_eq!(ml2.stt_calls.load(Ordering::SeqCst), 0);
    assert_eq!(fsm2.state(), FsmState::Idle);

    fsm2.handle_wake_or_start(true).await;
    fsm2.handle_audio_frame(&vec![0u8; 3200]).await;
    fsm2.handle_stop(false).await; // >= 3200 B -> STT -> local command "volume" -> IDLE
    for _ in 0..40 {
        if fsm2.state() == FsmState::Idle && ml2.stt_calls.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(ml2.stt_calls.load(Ordering::SeqCst), 1);
    assert_eq!(*local_cmds.lock().await, vec!["volume"]);
    assert_eq!(fsm2.state(), FsmState::Idle);

    codex.stop().await;
}

#[tokio::test]
async fn test_fsm_barge_in_and_approvals() {
    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(CodexConfig::default(), Some(store.clone()), Some(transport.clone()));
    assert!(codex.start().await.unwrap());

    let ml = FakeMl::new(vec![], "Расскажи историю");
    let station = SpyStation::new(Duration::from_secs(2));
    let publisher = SpyPublisher::new();

    let fsm = DialogueFsm::new(
        DialogueConfig {
            approval_timeout_sec: 0.15,
            ..Default::default()
        },
        store.clone(),
        ml.clone(),
        codex.clone(),
        station.clone(),
        publisher.clone(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.handle_wake_or_start(true).await;
    fsm.handle_transcribed_text("Расскажи длинную историю").await;
    transport
        .emit_delta("thr_1", "trn_1", "Жили-были в одном городе разработчики. ")
        .await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(fsm.state(), FsmState::Speaking);

    // Barge-in aborts HTTP clip, interrupts Codex, preserves voice_thread_id
    fsm.handle_wake_or_start(true).await;
    assert_eq!(fsm.state(), FsmState::Listening);
    assert_eq!(publisher.aborted.lock().await.len(), 1);
    assert_eq!(fsm.voice_thread_id().await.as_deref(), Some("thr_1"));
    assert!(transport
        .sent
        .lock()
        .await
        .iter()
        .any(|m| m.get("method").and_then(|v| v.as_str()) == Some("turn/interrupt")));

    // Return to idle then test approval confirm + timeout
    fsm.handle_stop(true).await;
    assert_eq!(fsm.state(), FsmState::Idle);

    let fast_station = SpyStation::new(Duration::ZERO);
    let fsm_appr = DialogueFsm::new(
        DialogueConfig {
            approval_timeout_sec: 0.2,
            ..Default::default()
        },
        store.clone(),
        ml.clone(),
        codex.clone(),
        fast_station,
        publisher.clone(),
        None,
        None,
        None,
        false,
    )
    .await;

    let req = CodexApprovalRequest {
        request_id: json!(1),
        thread_id: "thr_1".into(),
        turn_id: Some("t1".into()),
        command: "перезапустить контейнер".into(),
        reason: String::new(),
        raw_params: json!({}),
    };
    let f_clone = Arc::clone(&fsm_appr);
    let task = tokio::spawn(async move { f_clone.handle_approval_request(req).await });
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(fsm_appr.state(), FsmState::AwaitingApproval);
    fsm_appr.handle_transcribed_text("подтверждаю").await;
    let dec = task.await.unwrap();
    assert!(dec.approved);

    // Timeout -> denied
    let req2 = CodexApprovalRequest {
        request_id: json!(2),
        thread_id: "thr_1".into(),
        turn_id: Some("t2".into()),
        command: "перезагрузить хост".into(),
        reason: String::new(),
        raw_params: json!({}),
    };
    let dec2 = fsm_appr.handle_approval_request(req2).await;
    assert!(!dec2.approved);
    assert_eq!(dec2.reason, "timeout");

    codex.stop().await;
}

// =========================================================================
// 5. HTTP Server: Port Isolation, Bearer Auth, /readyz, /api/status, WAV
// =========================================================================

#[tokio::test]
async fn test_http_port_isolation_bearer_auth_readyz_and_streaming_wav() {
    let env: HashMap<String, String> = [
        ("ENGRAM_HOST", "127.0.0.1"),
        ("ENGRAM_TTS_HTTP_PORT", "0"),
        ("ENGRAM_ADMIN_HOST", "127.0.0.1"),
        ("ENGRAM_ADMIN_HTTP_PORT", "0"),
        ("ENGRAM_ADMIN_TOKEN", "operator-secret-token"),
        ("ENGRAM_TTS_CLIP_TTL_SEC", "0.15"),
        ("STATION_IP", "192.0.2.99"),
        ("STATION_ESPHOME_NOISE_PSK", "secret-psk-should-not-leak"),
        ("MUSIC_ASSISTANT_TOKEN", "secret-ma-token-should-not-leak"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();

    let cfg = AppConfig::load_from_map(&env);
    let store = StateStore::new(false);
    let auth_mgr = CodexDeviceAuthManager::new(cfg.codex.clone(), Some(store.clone()), None, true);
    let server = EngramHttpServer::new(cfg, store.clone());
    server.set_codex_auth_manager(auth_mgr.clone()).await;
    server.start().await.unwrap();

    let tts_base = format!("http://127.0.0.1:{}", server.tts_bound_port());
    let admin_base = format!("http://127.0.0.1:{}", server.admin_bound_port());
    let client = reqwest::Client::new();

    // 1. Strict port isolation: TTS port returns 200 on /healthz and 404 on ALL admin/dashboard routes
    let r = client.get(format!("{tts_base}/healthz")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    for blocked in ["/", "/readyz", "/api/status", "/api/tasks", "/internal/tasks", "/api/codex/login/status"] {
        let r = client.get(format!("{tts_base}{blocked}")).send().await.unwrap();
        assert_eq!(r.status(), 404, "TTS port must 404 on {blocked}");
    }
    let r = client
        .post(format!("{tts_base}/api/approvals/demo-appr-1/approve"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // 2. Honest /readyz: 503 degraded, 200 when fully ready
    let r = client.get(format!("{admin_base}/readyz")).send().await.unwrap();
    assert_eq!(r.status(), 503);
    let rd: Value = r.json().await.unwrap();
    assert_eq!(rd["ready"], false);
    assert_eq!(rd["checks"]["voice"]["vad_is_fallback"], true);

    store.update_station(|s| s.connected = true);
    store.set_codex_state(true, true, "ready", "ChatGPT");
    store.update_voice(|v| {
        v.vad_backend = "silero_onnx".into();
        v.stt_available = true;
        v.tts_available = true;
    });
    store.set_service_health("voice-pipeline", "ok", "real backends active");
    let r = client.get(format!("{admin_base}/readyz")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap()["ready"], true);

    // 3. Dashboard HTML & /api/status (zero secret leakage) + ?demo=degraded
    let html = client.get(format!("{admin_base}/")).send().await.unwrap().text().await.unwrap();
    assert!(html.contains("ENGRAM") && html.contains("Авторизация Codex"));

    let raw_status = client.get(format!("{admin_base}/api/status")).send().await.unwrap().text().await.unwrap();
    for secret in ["secret-psk-should-not-leak", "secret-ma-token-should-not-leak", "operator-secret-token", "192.0.2.99"] {
        assert!(!raw_status.contains(secret));
    }
    let status_json: Value = serde_json::from_str(&raw_status).unwrap();
    assert_eq!(status_json["admin_auth_required"], true);

    let demo_json: Value = client
        .get(format!("{admin_base}/api/status?demo=degraded"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(demo_json["demo_mode"], true);
    assert_eq!(demo_json["status"], "degraded");
    assert_eq!(demo_json["voice"]["vad_backend"], "silero_onnx");
    assert!(demo_json["dialogue"]["transcript"].as_array().unwrap().len() >= 8);

    // 4. Bearer auth enforcement + concurrent approve/deny (200 + 409)
    let (rec, rx) = store.create_approval("перезапустить сервис", "codex", 15.0, None);
    let r_unauth = client
        .post(format!("{admin_base}/api/approvals/{}/approve", rec.approval_id))
        .send()
        .await
        .unwrap();
    assert_eq!(r_unauth.status(), 401);
    assert_eq!(r_unauth.headers()["www-authenticate"], "Bearer");

    let (r_ok, r_deny) = tokio::join!(
        client
            .post(format!("{admin_base}/api/approvals/{}/approve", rec.approval_id))
            .bearer_auth("operator-secret-token")
            .send(),
        client
            .post(format!("{admin_base}/api/approvals/{}/deny", rec.approval_id))
            .bearer_auth("operator-secret-token")
            .send(),
    );
    let mut codes = vec![r_ok.unwrap().status().as_u16(), r_deny.unwrap().status().as_u16()];
    codes.sort();
    assert_eq!(codes, vec![200, 409]);
    assert!(rx.await.is_ok());

    // 5. Codex demo login start/cancel via Bearer auth
    let r_login = client
        .post(format!("{admin_base}/api/codex/login/start"))
        .bearer_auth("operator-secret-token")
        .send()
        .await
        .unwrap();
    assert_eq!(r_login.status(), 200);
    let login_json: Value = r_login.json().await.unwrap();
    assert_eq!(login_json["verification_url"], DEMO_VERIFICATION_URL);
    assert_eq!(login_json["user_code"], DEMO_USER_CODE);

    // 6. Static WAV single-use + Streaming WAV (0xFFFFFFFF headers) + repeat GET 404 + TTL expiration
    let clips = server.clips();
    let (static_id, _) = clips.create_static_wav_clip(&[2u8, 0].repeat(80), 24000);
    let r1 = client.get(format!("{tts_base}/tts/{static_id}.wav")).send().await.unwrap();
    assert_eq!(r1.status(), 200);
    let body = r1.bytes().await.unwrap();
    assert_eq!(&body[0..4], b"RIFF");
    assert_eq!(u32::from_le_bytes(body[4..8].try_into().unwrap()) as usize, body.len() - 8);
    let r2 = client.get(format!("{tts_base}/tts/{static_id}.wav")).send().await.unwrap();
    assert_eq!(r2.status(), 404);

    let (stream_id, _) = clips.create_stream_clip(24000);
    let clips_prod = Arc::clone(&clips);
    let sid_clone = stream_id.clone();
    let prod = tokio::spawn(async move {
        clips_prod.push_pcm_chunk(&sid_clone, [3u8, 4].repeat(64)).await;
        tokio::time::sleep(Duration::from_millis(15)).await;
        clips_prod.finish_clip(&sid_clone).await;
    });
    let rs = client.get(format!("{tts_base}/tts/{stream_id}.wav")).send().await.unwrap();
    assert_eq!(rs.status(), 200);
    assert_eq!(rs.headers()["content-type"], "audio/wav");
    let wav_stream = rs.bytes().await.unwrap();
    assert_eq!(&wav_stream[0..4], b"RIFF");
    assert_eq!(u32::from_le_bytes(wav_stream[4..8].try_into().unwrap()), 0xFFFF_FFFF);
    assert_eq!(wav_stream.len(), 44 + 128);
    prod.await.unwrap();

    // Active streaming clip survives past created_at + ttl (150ms) while chunks keep flowing
    let (long_stream_id, _) = clips.create_stream_clip(24000);
    let clips_long = Arc::clone(&clips);
    let lsid = long_stream_id.clone();
    let long_prod = tokio::spawn(async move {
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_millis(60)).await;
            clips_long.prune_expired();
            clips_long.push_pcm_chunk(&lsid, [5u8, 6].repeat(32)).await;
        }
        clips_long.finish_clip(&lsid).await;
    });
    let r_long = client
        .get(format!("{tts_base}/tts/{long_stream_id}.wav"))
        .send()
        .await
        .unwrap();
    assert_eq!(r_long.status(), 200);
    let long_bytes = r_long.bytes().await.unwrap();
    assert_eq!(long_bytes.len(), 44 + 4 * 64);
    long_prod.await.unwrap();

    // TTL expiration for unclaimed static clip
    let (exp_id, _) = clips.create_static_wav_clip(&[0u8; 64], 24000);
    tokio::time::sleep(Duration::from_millis(180)).await;
    let r_exp = client.get(format!("{tts_base}/tts/{exp_id}.wav")).send().await.unwrap();
    assert_eq!(r_exp.status(), 404);

    auth_mgr.shutdown().await;
    server.stop().await;
}

// =========================================================================
// 6. Audit Verification Tests (P1/P2 critical logic)
// =========================================================================

#[tokio::test]
async fn test_fsm_handle_stop_and_unrecognized_empty_stt_in_awaiting_approval() {
    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(CodexConfig::default(), Some(store.clone()), Some(transport));
    assert!(codex.start().await.unwrap());

    let ml = FakeMl::new(vec![], "");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig {
            approval_timeout_sec: 3.0,
            ..Default::default()
        },
        store.clone(),
        ml.clone(),
        codex.clone(),
        station,
        publisher,
        None,
        None,
        None,
        true,
    )
    .await;

    let req = CodexApprovalRequest {
        request_id: json!(42),
        thread_id: "thr_1".into(),
        turn_id: Some("t1".into()),
        command: "перезапустить сервис".into(),
        reason: String::new(),
        raw_params: json!({}),
    };
    let f_clone = Arc::clone(&fsm);
    let approval_task = tokio::spawn(async move { f_clone.handle_approval_request(req).await });

    for _ in 0..40 {
        if fsm.state() == FsmState::AwaitingApproval {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::AwaitingApproval);

    // 1. Non-abort handle_stop with empty STT resets utterance_finalized and keeps approval pending
    *ml.stt_text.lock().await = "".into();
    fsm.handle_audio_frame(&vec![1u8; 3200]).await;
    fsm.handle_stop(false).await;
    for _ in 0..40 {
        if ml.stt_calls.load(Ordering::SeqCst) >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fsm.state(), FsmState::AwaitingApproval);
    assert!(!approval_task.is_finished());

    // 2. Unrecognized STT ("ну подожди") must NOT deny; resets utterance_finalized and keeps waiting
    *ml.stt_text.lock().await = "ну подожди секунду".into();
    fsm.handle_audio_frame(&vec![2u8; 3200]).await;
    fsm.handle_stop(false).await;
    for _ in 0..40 {
        if ml.stt_calls.load(Ordering::SeqCst) >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 2);
    assert_eq!(fsm.state(), FsmState::AwaitingApproval);
    assert!(!approval_task.is_finished());

    // 3. Explicit confirmation via handle_stop resolves approval as approved
    *ml.stt_text.lock().await = "подтверждаю".into();
    fsm.handle_audio_frame(&vec![3u8; 3200]).await;
    fsm.handle_stop(false).await;
    let dec = tokio::time::timeout(Duration::from_secs(2), approval_task)
        .await
        .expect("approval should resolve promptly")
        .unwrap();
    assert!(dec.approved);
    assert_eq!(dec.reason, "approved");

    codex.stop().await;
}

#[tokio::test]
async fn test_codex_disconnect_unblocks_fsm_resets_ducking_and_fails_tasks() {
    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(codex.start().await.unwrap());

    let ml = FakeMl::new(vec![], "Расскажи новости");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let duck_events = Arc::new(Mutex::new(Vec::<bool>::new()));
    let duck_ref = Arc::clone(&duck_events);

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        ml.clone(),
        codex.clone(),
        station.clone(),
        publisher.clone(),
        None,
        Some(Arc::new(move |active| {
            let d = Arc::clone(&duck_ref);
            Box::pin(async move {
                d.lock().await.push(active);
            })
        })),
        None,
        true,
    )
    .await;

    let task_mgr = BackgroundTaskManager::new(codex.clone(), store.clone(), None).await;

    // Put FSM into Thinking (with ducking active) and spawn a running background task
    fsm.handle_wake_or_start(true).await;
    fsm.handle_transcribed_text("Длинный запрос").await;
    assert_eq!(fsm.state(), FsmState::Thinking);
    assert!(*duck_events.lock().await.last().unwrap());

    let spawned = task_mgr
        .spawn("Фоновая сборка", "Собери проект", None)
        .await;
    let task_id = spawned["task_id"].as_str().unwrap().to_string();
    for _ in 0..40 {
        let st = task_mgr.get_status(&task_id).await;
        if st["progress"] == "Выполняется в фоне" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(task_mgr.get_status(&task_id).await["status"], "running");
    let run_ends_before = station.run_ends.load(Ordering::SeqCst);

    // Simulate unexpected Codex transport EOF
    transport.close().await.unwrap();

    for _ in 0..50 {
        if fsm.state() == FsmState::Idle
            && task_mgr.get_status(&task_id).await["status"] == "failed"
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(!(*duck_events.lock().await.last().unwrap()));
    assert!(station.run_ends.load(Ordering::SeqCst) > run_ends_before);
    assert_eq!(task_mgr.get_status(&task_id).await["status"], "failed");
    assert!(!codex.is_connected());
}

#[tokio::test]
async fn test_codex_device_auth_cancel_no_deadlock() {
    let tmp = tempfile::tempdir().unwrap();
    let codex_home = tmp.path().join("codex_home");
    let fake_login = tmp.path().join("hang_after_eof.sh");
    // Emits URL & code, closes stdout/stderr immediately (so monitor_process enters wait loop!),
    // then sleeps for 30s so cancel MUST terminate it without deadlocking on Mutex<Child>.
    std::fs::write(
        &fake_login,
        "#!/bin/sh\n\
         echo 'Open https://auth.openai.com/codex/device'\n\
         echo 'Code: ABCD-EF12'\n\
         exec 1>&- 2>&-\n\
         sleep 30\n",
    )
    .unwrap();

    let store = StateStore::new(false);
    let cfg = CodexConfig {
        codex_home,
        ..Default::default()
    };
    let mgr = CodexDeviceAuthManager::with_options(
        cfg,
        Some(store),
        None,
        false,
        Duration::from_secs(60),
        Some(vec!["/bin/sh".into(), fake_login.to_string_lossy().into()]),
        Duration::from_millis(200),
    );

    let st = mgr.start(Duration::from_secs(2)).await;
    assert_eq!(st.status, "awaiting_user");
    assert_eq!(st.user_code.as_deref(), Some("ABCD-EF12"));

    // Give monitor_process time to observe pipe EOF and enter the wait loop
    tokio::time::sleep(Duration::from_millis(80)).await;

    let cancelled = tokio::time::timeout(Duration::from_secs(2), mgr.cancel())
        .await
        .expect("CodexDeviceAuthManager::cancel must not deadlock");
    assert_eq!(cancelled.status, "cancelled");
}

#[tokio::test]
async fn test_http_ml_client_against_local_server() {
    use axum::body::Bytes;
    use axum::extract::Query;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use tokio::net::TcpListener;

    let router = Router::new()
        .route("/healthz", get(|| async { Json(json!({ "status": "ok" })) }))
        .route(
            "/readyz",
            get(|| async {
                Json(json!({
                    "ready": true,
                    "status": "ok",
                    "vad": { "backend": "silero_onnx", "ready": true, "detail": "ok" },
                    "stt": { "engine": "gigaam_onnx:v2_rnnt", "model": "v2_rnnt", "available": true, "detail": "ok" },
                    "tts": { "engine": "piper:ru", "speaker": "dmitri", "sample_rate": 22050, "available": true, "detail": "ok" }
                }))
            }),
        )
        .route(
            "/v1/vad/reset",
            post(|Json(body): Json<Value>| async move {
                Json(json!({ "ok": true, "session_id": body["session_id"] }))
            }),
        )
        .route(
            "/v1/vad/frame",
            post(
                |Query(q): Query<HashMap<String, String>>, body: Bytes| async move {
                    let sid = q.get("session_id").cloned().unwrap_or_default();
                    Json(json!({
                        "state": if body.len() >= 1024 { "speaking" } else { "waiting_speech" },
                        "speech_prob": 0.92,
                        "should_finalize": false,
                        "reason": sid
                    }))
                },
            ),
        )
        .route(
            "/v1/stt/transcribe",
            post(|headers: HeaderMap, body: Bytes| async move {
                let sr = headers
                    .get("x-sample-rate")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("0");
                Json(json!({
                    "text": format!("bytes={} sr={}", body.len(), sr),
                    "engine": "gigaam_onnx:v2_rnnt",
                    "latency_ms": 33.5,
                    "language": "ru"
                }))
            }),
        )
        .route(
            "/v1/tts/synthesize",
            post(|Json(body): Json<Value>| async move {
                let text = body["text"].as_str().unwrap_or("");
                if text == "FAIL" {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "ok": false, "error": "boom" })),
                    )
                        .into_response();
                }
                let mut hdrs = HeaderMap::new();
                hdrs.insert("x-sample-rate", "22050".parse().unwrap());
                hdrs.insert("x-engine", "piper:ru".parse().unwrap());
                hdrs.insert("x-latency-ms", "14.2".parse().unwrap());
                (StatusCode::OK, hdrs, Bytes::from_static(&[1, 2, 3, 4, 5, 6])).into_response()
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let ml_cfg = MlWorkerConfig {
        url: format!("http://127.0.0.1:{port}"),
        timeout_sec: 5.0,
        vad_timeout_sec: 2.0,
        mock_mode: false,
    };
    let voice_cfg = VoiceConfig::default();
    let client = HttpMlClient::new(&ml_cfg, &voice_cfg).unwrap();

    assert!(client.healthz().await.unwrap());
    let readyz = client.readyz().await.unwrap();
    assert!(readyz.ready);
    assert_eq!(readyz.tts.sample_rate, 22050);
    assert_eq!(client.tts_sample_rate(), 22050);

    client.vad_reset("sess-http-1").await.unwrap();
    let vd = client.vad_frame("sess-http-1", &[0u8; 1024]).await.unwrap();
    assert_eq!(vd.state, VadState::Speaking);
    assert_eq!(vd.reason, "sess-http-1");

    let stt = client.stt_transcribe(&[7u8; 640], 16000).await.unwrap();
    assert_eq!(stt.text, "bytes=640 sr=16000");
    assert_eq!(stt.engine, "gigaam_onnx:v2_rnnt");

    let tts = client.tts_synthesize("Привет").await.unwrap();
    assert_eq!(tts.pcm16, vec![1, 2, 3, 4, 5, 6]);
    assert_eq!(tts.sample_rate, 22050);
    assert_eq!(tts.engine, "piper:ru");

    assert!(client.tts_synthesize("FAIL").await.is_err());

    srv.abort();
}

// =========================================================================
// 7. RU TTS Normalizer, Streaming item/completed, total_ms & Thread Warmup
// =========================================================================

#[test]
fn test_ru_tts_normalizer_and_speed() {
    let cases = [
        ("+7 °C", "плюс семь градусов Цельсия"),
        ("-5°", "минус пять градусов"),
        ("+11 °C", "плюс одиннадцать градусов Цельсия"),
        ("−1 °C", "минус один градус Цельсия"),
        ("72 °F", "семьдесят два градуса Фаренгейта"),
        ("18:30", "восемнадцать тридцать"),
        ("09:05", "девять ноль пять"),
        ("2 декабря", "второго декабря"),
        ("02.12.2026", "второго декабря две тысячи двадцать шестого года"),
        ("2026 г.", "две тысячи двадцать шестого года"),
        ("г. Москва", "город Москва"),
        ("25%", "двадцать пять процентов"),
        ("8 км/ч", "восемь километров в час"),
        ("760 мм рт. ст.", "семьсот шестьдесят миллиметров ртутного столба"),
        ("100 руб.", "сто рублей"),
        ("2 ₽", "два рубля"),
        ("$10", "десять долларов"),
        ("21$", "двадцать один доллар"),
        ("15€", "пятнадцать евро"),
        ("128 ГБ", "сто двадцать восемь гигабайт"),
        ("1 мин и 2 сек", "одна минута и две секунды"),
        ("т.д., т.п., т.е.", "так далее, тому подобное, то есть"),
        ("3.5", "три целых пять десятых"),
        ("1,05", "одна целая пять сотых"),
        ("1000", "одна тысяча"),
        ("2000000", "два миллиона"),
        ("Wi-Fi и Docker на Home Assistant", "вай фай и докер на хоум ассистант"),
        ("Цена 500 руб. за штуку", "Цена пятьсот рублей за штуку"),
        ("500 руб., скидка", "пятьсот рублей, скидка"),
        ("5-7 °C", "пять-семь градусов Цельсия"),
        ("10-15%", "десять-пятнадцать процентов"),
        ("1.5-2.5", "одна целая пять десятых-две целых пять десятых"),
        ("+7°c", "плюс семь градусов Цельсия"),
        ("72°f", "семьдесят два градуса Фаренгейта"),
        ("5 кг\tи 2 м\nдома", "пять килограммов и два метра дома"),
        ("1 мин\tи 2 сек.\nготово", "одна минута и две секунды готово"),
        ("500 руб.\tскидка", "пятьсот рублей скидка"),
    ];
    for (input, expected) in cases {
        let got = normalize_for_tts(input);
        assert_eq!(got, expected, "input={input}");
    }

    let weather = "Сейчас в Нью-Йорке (2 декабря, 18:30) около +7 °C, ветер 8 км/ч, \
                   давление 760 мм рт. ст., днём до +11 °C и 25% осадков. \
                   Источник: [Weather Underground](https://www.wunderground.com/weather/us/ny/new-york-city). \
                   Сервер ENGRAM на Linux (Docker, Wi-Fi, v4).";
    let normalized = normalize_for_tts(weather);
    assert!(
        !normalized.chars().any(|c| c.is_ascii_alphanumeric()),
        "raw ASCII alphanumeric leaked into TTS text: {normalized}"
    );
    assert!(normalized.contains("плюс семь градусов Цельсия"));
    assert!(normalized.contains("восемь километров в час"));
    assert!(normalized.contains("второго декабря"));
    assert!(normalized.contains("плюс одиннадцать градусов Цельсия"));
    assert!(!normalized.contains("https://"));
    assert!(!normalized.contains("wunderground.com"));

    // Micro-benchmark: must stay well under 1 ms per call
    let iters = 200u32;
    let started = Instant::now();
    for _ in 0..iters {
        std::hint::black_box(normalize_for_tts(weather));
    }
    let avg_ms = started.elapsed().as_secs_f64() * 1000.0 / (iters as f64);
    eprintln!("normalize_for_tts avg_ms={avg_ms:.4}");
    #[cfg(not(debug_assertions))]
    assert!(avg_ms < 1.0, "normalizer too slow in release: {avg_ms:.4} ms");
    #[cfg(debug_assertions)]
    assert!(avg_ms < 5.0, "normalizer too slow in debug: {avg_ms:.4} ms");
}

#[tokio::test]
async fn test_fsm_item_completed_flushes_and_normalizes_tts_only() {
    let ml = FakeMl::new(vec![], "погода в нью-йорке");
    let station = SpyStation::new(Duration::from_millis(120));
    let publisher = SpyPublisher::new();
    let store = StateStore::new(false);

    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    let transport_task = Arc::clone(&transport);
    tokio::spawn(async move {
        // Wait until turn/start is sent
        for _ in 0..100 {
            let has_turn = transport_task
                .sent
                .lock()
                .await
                .iter()
                .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("turn/start"));
            if has_turn {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        let tid = "thr_1";
        let turn_id = "trn_1";
        transport_task
            .emit_delta(tid, turn_id, "Проверю погоду в Нью-Йорке.")
            .await;
        transport_task.push_server_message(json!({
            "jsonrpc": "2.0",
            "method": "item/completed",
            "params": {
                "threadId": tid,
                "turnId": turn_id,
                "item": { "type": "agentMessage", "text": "Проверю погоду в Нью-Йорке." }
            }
        }));
        tokio::time::sleep(Duration::from_millis(60)).await;
        transport_task.emit_delta(tid, turn_id, "Сейчас +7 °C.").await;
        transport_task.push_server_message(json!({
            "jsonrpc": "2.0",
            "method": "item/completed",
            "params": {
                "threadId": tid,
                "turnId": turn_id,
                "item": { "type": "agentMessage", "text": "Сейчас +7 °C." }
            }
        }));
        transport_task.emit_completed(tid, turn_id, None).await;
    });

    fsm.handle_transcribed_text("Какая погода в Нью-Йорке?").await;

    // Wait briefly for first phrase to reach TTS before turn/completed finishes
    tokio::time::sleep(Duration::from_millis(45)).await;
    {
        let spoken = ml.spoken.lock().await;
        assert!(
            !spoken.is_empty(),
            "first agentMessage must be flushed to TTS on item/completed before turn/completed"
        );
        assert_eq!(spoken[0], "Проверю погоду в Нью-Йорке.");
    }

    for _ in 0..40 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let spoken = ml.spoken.lock().await.clone();
    assert_eq!(
        spoken,
        vec![
            "Проверю погоду в Нью-Йорке.",
            "Сейчас плюс семь градусов Цельсия."
        ]
    );
    for s in &spoken {
        assert!(!s.chars().any(|c| c.is_ascii_alphanumeric()));
    }

    let snap = store.snapshot(None, None, false);
    let assistant_msg = snap["dialogue"]["transcript"]
        .as_array()
        .expect("transcript array")
        .iter()
        .rev()
        .find(|e| e["role"].as_str() == Some("assistant"))
        .expect("assistant transcript entry");
    assert_eq!(
        assistant_msg["text"].as_str(),
        Some("Проверю погоду в Нью-Йорке. Сейчас +7 °C.")
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_fsm_total_ms_excludes_user_speech_duration() {
    let ml = FakeMl::new(
        vec![VadDecision {
            state: VadState::SpeechEnded,
            speech_prob: 0.1,
            should_finalize: true,
            reason: "silence".into(),
        }],
        "привет",
    );
    let station = SpyStation::new(Duration::from_millis(2));
    let publisher = SpyPublisher::new();
    let store = StateStore::new(false);

    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    let transport_task = Arc::clone(&transport);
    tokio::spawn(async move {
        for _ in 0..100 {
            let has_turn = transport_task
                .sent
                .lock()
                .await
                .iter()
                .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("turn/start"));
            if has_turn {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
        transport_task
            .emit_delta("thr_1", "trn_1", "Привет!")
            .await;
        transport_task
            .emit_completed("thr_1", "trn_1", None)
            .await;
    });

    fsm.handle_wake_or_start(true).await;
    // Simulate user speaking for 150ms
    tokio::time::sleep(Duration::from_millis(150)).await;
    fsm.handle_audio_frame(&[0u8; 1024]).await;

    for _ in 0..40 {
        if fsm.state() == FsmState::Idle
            && store.snapshot(None, None, false)["dialogue"]["latencies"]["total_ms"].is_number()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let total_ms = store.snapshot(None, None, false)["dialogue"]["latencies"]["total_ms"]
        .as_f64()
        .expect("total_ms recorded");
    assert!(
        total_ms < 120.0,
        "total_ms ({total_ms} ms) must exclude 150ms user speaking duration"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_fsm_eager_voice_thread_warmup_and_singleflight() {
    // 1. Mock mode / unauthenticated: warmup is a clean no-op
    let ml = FakeMl::new(vec![], "тест");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let store = StateStore::new(false);
    let codex_mock = CodexRpcClient::new(
        CodexConfig {
            mock_mode: true,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        None,
    );
    codex_mock.start().await.unwrap();
    let fsm_mock = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn MlBackend>,
        Arc::clone(&codex_mock),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;
    fsm_mock.spawn_warmup_voice_thread();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(fsm_mock.voice_thread_id().await, None);

    // 2. Connected & authenticated: warmup creates thread non-blockingly and singleflight prevents duplicate thread/start
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        StateStore::new(false),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.spawn_warmup_voice_thread();
    let (r1, r2) = tokio::join!(fsm.ensure_voice_thread(), fsm.ensure_voice_thread());
    assert_eq!(r1.unwrap(), "thr_1");
    assert_eq!(r2.unwrap(), "thr_1");
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(transport.thread_seq.load(Ordering::SeqCst), 1);
    assert_eq!(fsm.voice_thread_id().await.as_deref(), Some("thr_1"));

    codex.stop().await;
}

#[tokio::test]
async fn test_probe_music_assistant_statuses() {
    use engram_core::config::MediaConfig;
    use engram_core::media_client::MediaClient;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn serve_once(status_line: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    let make_client = |url: String| {
        MediaClient::new(&MediaConfig {
            music_assistant_url: url,
            music_assistant_token: engram_core::config::SecretString::secret("test-token"),
            ..MediaConfig::default()
        })
        .unwrap()
    };

    // 200 OK -> connected
    let (ok_200, detail_200) = make_client(serve_once("200 OK").await)
        .probe_music_assistant()
        .await;
    assert!(ok_200);
    assert_eq!(detail_200, "connected");

    // 403 Forbidden -> auth required (false)
    let (ok_403, detail_403) = make_client(serve_once("403 Forbidden").await)
        .probe_music_assistant()
        .await;
    assert!(!ok_403);
    assert_eq!(detail_403, "auth required (HTTP 403)");

    // 401 Unauthorized -> auth required (false)
    let (ok_401, detail_401) = make_client(serve_once("401 Unauthorized").await)
        .probe_music_assistant()
        .await;
    assert!(!ok_401);
    assert_eq!(detail_401, "auth required (HTTP 401)");

    // 500 Internal Server Error -> HTTP 500 (false)
    let (ok_500, detail_500) = make_client(serve_once("500 Internal Server Error").await)
        .probe_music_assistant()
        .await;
    assert!(!ok_500);
    assert_eq!(detail_500, "HTTP 500");

    // Unreachable port -> unreachable (...) (false)
    let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);
    let (ok_err, detail_err) = make_client(format!("http://{closed_addr}"))
        .probe_music_assistant()
        .await;
    assert!(!ok_err);
    assert!(detail_err.starts_with("unreachable ("), "got: {detail_err}");
}

#[tokio::test]
async fn test_codex_realtime_fallback_and_mode_toggle() {
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use engram_core::ml_client::{VadDecision, VadState};

    assert_eq!(VoicePipelineMode::from_env_str("local"), VoicePipelineMode::Local);
    assert_eq!(
        VoicePipelineMode::from_env_str("codex_realtime"),
        VoicePipelineMode::CodexRealtime
    );

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(
        vec![VadDecision {
            state: VadState::SpeechEnded,
            speech_prob: 0.9,
            should_finalize: true,
            reason: "silence".to_string(),
        }],
        "привет",
    );
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig {
            follow_up_timeout_sec: 0.08,
            ..DialogueConfig::default()
        },
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_fallback_local: true,
        ..VoiceConfig::default()
    })
    .await;

    let snap_before = store.snapshot(None, None, false);
    assert_eq!(snap_before["voice"]["pipeline_mode"], "codex_realtime");

    // Emit thread/realtime/error once thread/realtime/start is sent so startup fails fast -> fallback
    let tx_err = transport.tx_in.clone();
    let transport_wait = Arc::clone(&transport);
    tokio::spawn(async move {
        for _ in 0..100 {
            let started = transport_wait
                .sent
                .lock()
                .await
                .iter()
                .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("thread/realtime/start"));
            if started {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let _ = tx_err.send(Some(json!({
            "jsonrpc": "2.0",
            "method": "thread/realtime/error",
            "params": { "threadId": "thr_1", "message": "simulated SDP failure" }
        })));
    });

    fsm.handle_wake_or_start(true).await;
    assert_eq!(fsm.state(), FsmState::Listening);

    let mut snap_fb = store.snapshot(None, None, false);
    for _ in 0..40 {
        if snap_fb["voice"]["realtime_status"] == "fallback" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        snap_fb = store.snapshot(None, None, false);
    }
    assert_eq!(snap_fb["voice"]["realtime_status"], "fallback");
    assert!(snap_fb["voice"]["realtime_last_fallback_reason"].is_string());

    // Local pipeline completes the turn
    fsm.handle_audio_frame(&vec![0u8; 3200]).await;
    for _ in 0..40 {
        if ml.stt_calls.load(Ordering::SeqCst) == 1 && fsm.active_turn_id().await.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 1);
    transport
        .emit_delta("thr_1", "trn_1", "Привет! Чем помочь?")
        .await;
    transport.emit_completed("thr_1", "trn_1", None).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(station.announces.lock().await.len(), 1);

    // Mode toggle back to local & clean abort
    fsm.set_pipeline_mode(VoicePipelineMode::Local).await;
    assert_eq!(fsm.pipeline_mode().await, VoicePipelineMode::Local);
    let snap_local = store.snapshot(None, None, false);
    assert_eq!(snap_local["voice"]["pipeline_mode"], "local");
    assert_eq!(snap_local["voice"]["realtime_status"], "inactive");

    // Simulate fallback status then switch back to CodexRealtime: fallback & reason must reset
    store.update_voice(|v| {
        v.realtime_status = "fallback".to_string();
        v.realtime_last_fallback_reason = Some("stale fallback".to_string());
    });
    fsm.set_pipeline_mode(VoicePipelineMode::CodexRealtime).await;
    let snap_rt = store.snapshot(None, None, false);
    assert_eq!(snap_rt["voice"]["pipeline_mode"], "codex_realtime");
    assert_eq!(snap_rt["voice"]["realtime_status"], "inactive");
    assert!(snap_rt["voice"]["realtime_last_fallback_reason"].is_null());

    fsm.set_pipeline_mode(VoicePipelineMode::Local).await;

    fsm.handle_wake_or_start(true).await;
    assert_eq!(fsm.state(), FsmState::Listening);
    fsm.handle_stop(true).await;
    assert_eq!(fsm.state(), FsmState::Idle);

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_full_lifecycle_and_dedup() {
    use engram_core::codex::realtime_webrtc::{
        RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE,
    };
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::fsm::{AudioClipPublisher, StationBridge};

    struct RtSpyStation {
        stt_ends: Mutex<Vec<String>>,
        announces: Mutex<Vec<(String, bool)>>,
    }
    #[async_trait]
    impl StationBridge for RtSpyStation {
        async fn send_run_start(&self) {}
        async fn send_stt_end(&self, text: &str) {
            self.stt_ends.lock().await.push(text.to_string());
        }
        async fn send_run_end(&self) {}
        async fn announce(&self, media_url: &str, _text: &str, start_conv: bool, _t: Duration) -> bool {
            tokio::time::sleep(Duration::from_millis(40)).await;
            self.announces.lock().await.push((media_url.to_string(), start_conv));
            true
        }
    }

    struct RtSpyPublisher {
        stream_sample_rates: std::sync::Mutex<Vec<u32>>,
        stream_chunks: Mutex<Vec<Vec<u8>>>,
        finished_clips: Mutex<Vec<String>>,
        seq: AtomicUsize,
    }
    #[async_trait]
    impl AudioClipPublisher for RtSpyPublisher {
        fn create_stream_clip(&self, sr: u32) -> (String, String) {
            self.stream_sample_rates.lock().unwrap().push(sr);
            let id = format!("rt-{}", self.seq.fetch_add(1, Ordering::SeqCst) + 1);
            let url = format!("http://127.0.0.1:8095/tts/{id}.wav");
            (id, url)
        }
        async fn push_pcm_chunk(&self, _clip_id: &str, pcm16: Vec<u8>) {
            self.stream_chunks.lock().await.push(pcm16);
        }
        async fn finish_clip(&self, clip_id: &str) {
            self.finished_clips.lock().await.push(clip_id.to_string());
        }
        async fn abort_clip(&self, _clip_id: &str) {}
        fn create_static_wav_clip(&self, _pcm16: &[u8], _sr: u32) -> (String, String) {
            let id = format!("rt-static-{}", self.seq.fetch_add(1, Ordering::SeqCst) + 1);
            let url = format!("http://127.0.0.1:8095/tts/{id}.wav");
            (id, url)
        }
    }

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let station = Arc::new(RtSpyStation {
        stt_ends: Mutex::new(Vec::new()),
        announces: Mutex::new(Vec::new()),
    });
    let publisher = Arc::new(RtSpyPublisher {
        stream_sample_rates: std::sync::Mutex::new(Vec::new()),
        stream_chunks: Mutex::new(Vec::new()),
        finished_clips: Mutex::new(Vec::new()),
        seq: AtomicUsize::new(0),
    });
    let fsm = DialogueFsm::new(
        DialogueConfig {
            follow_up_timeout_sec: 0.06,
            ..DialogueConfig::default()
        },
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 0.08,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;
    assert_eq!(fsm.state(), FsmState::Listening);

    ev_tx
        .send(RealtimeEvent::UserTranscriptDone("Привет".to_string()))
        .unwrap();
    // Initial comfort-noise silence packet must be skipped
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![0u8; 1920],
            peak: 5,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(fsm.state(), FsmState::Listening);

    // First non-silence chunk transitions to Speaking and creates 24kHz stream clip
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; 1920],
            peak: 1500,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(fsm.state(), FsmState::Speaking);
    assert_eq!(station.stt_ends.lock().await.len(), 1);
    assert_eq!(publisher.stream_chunks.lock().await.len(), 1);
    assert_eq!(
        *publisher.stream_sample_rates.lock().unwrap().first().unwrap(),
        REALTIME_STREAM_SAMPLE_RATE
    );

    // AssistantTranscriptDone updates text without closing clip early; duplicate AssistantTurnDone is a no-op
    ev_tx
        .send(RealtimeEvent::AssistantTranscriptDone(
            "Как помочь?".to_string(),
        ))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone("Как помочь?".to_string()))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone("Как помочь?".to_string()))
        .unwrap();

    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(publisher.finished_clips.lock().await.len(), 1);
    assert_eq!(station.announces.lock().await.len(), 2);
    let snap = store.snapshot(None, None, false);
    let transcripts = snap["dialogue"]["transcript"].as_array().unwrap();
    let user_msgs: Vec<_> = transcripts
        .iter()
        .filter(|t| t["role"] == "user")
        .collect();
    assert_eq!(user_msgs.len(), 1);
    assert_eq!(user_msgs[0]["text"], "Привет");
    let assistant_msgs: Vec<_> = transcripts
        .iter()
        .filter(|t| t["role"] == "assistant")
        .collect();
    assert_eq!(assistant_msgs.len(), 1);
    assert_eq!(assistant_msgs[0]["text"], "Как помочь?");
    assert_eq!(fsm.state(), FsmState::FollowUp);

    // Follow-up times out -> Idle
    tokio::time::sleep(Duration::from_millis(90)).await;
    assert_eq!(fsm.state(), FsmState::Idle);

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_midturn_error_buffered_fallback() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(vec![], "включи свет");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_fallback_local: true,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&vec![0u8; 3200]).await;
    assert_eq!(fsm.state(), FsmState::Listening);

    // Error delivered INSIDE run_realtime_event_loop must NOT self-abort
    ev_tx
        .send(RealtimeEvent::Error("mid-turn ICE drop".to_string()))
        .unwrap();

    for _ in 0..50 {
        if ml.stt_calls.load(Ordering::SeqCst) == 1 && station.announces.lock().await.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 1);
    assert_eq!(station.announces.lock().await.len(), 1);
    assert_eq!(fsm.state(), FsmState::Idle);

    let snap = store.snapshot(None, None, false);
    assert_eq!(snap["voice"]["realtime_status"], "fallback");
    assert_eq!(
        snap["voice"]["realtime_last_fallback_reason"],
        "mid-turn ICE drop"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_local_command_interception() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let local_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
    let local_cmds_c = Arc::clone(&local_cmds);
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        Some(Arc::new(move |cmd| {
            let cmds = Arc::clone(&local_cmds_c);
            Box::pin(async move {
                cmds.lock().await.push(cmd.action);
                true
            })
        })),
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;

    ev_tx
        .send(RealtimeEvent::UserTranscriptDone("стоп".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    assert_eq!(*local_cmds.lock().await, vec!["pause".to_string()]);
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(station.announces.lock().await.len(), 0);

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_abort_and_idle_teardown() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 0.04,
        ..VoiceConfig::default()
    })
    .await;

    // 1. Explicit abort during active realtime turn
    let (_ev_tx1, ev_rx1) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx1).await;
    fsm.begin_realtime_turn_for_test(&[]).await;
    assert_eq!(fsm.state(), FsmState::Listening);
    fsm.handle_stop(true).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(
        store.snapshot(None, None, false)["voice"]["realtime_status"],
        "inactive"
    );

    // 2. Idle teardown after empty-audio AssistantTurnDone (no self-abort)
    let (ev_tx2, ev_rx2) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx2).await;
    fsm.begin_realtime_turn_for_test(&[]).await;
    store.update_voice(|v| v.realtime_status = "connected".to_string());
    ev_tx2
        .send(RealtimeEvent::AssistantTurnDone("Ок.".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(
        store.snapshot(None, None, false)["voice"]["realtime_status"],
        "inactive"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_admin_http_voice_mode_toggle() {
    use engram_core::config::SecretString;
    let mut cfg = AppConfig::default();
    cfg.server.port = 0;
    cfg.server.admin_port = 0;
    cfg.server.admin_token = SecretString::secret("test-admin-token");
    cfg.codex.mock_mode = true;

    let store = StateStore::new(false);
    let codex = CodexRpcClient::new(cfg.codex.clone(), Some(store.clone()), None);
    codex.start().await.unwrap();
    let fsm = DialogueFsm::new(
        cfg.dialogue.clone(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    let server = EngramHttpServer::new(cfg, store.clone());
    server.set_dialogue_fsm(Arc::clone(&fsm)).await;
    server.start().await.unwrap();

    let admin_base = format!("http://127.0.0.1:{}", server.admin_bound_port());
    let client = reqwest::Client::new();

    // Valid switch to codex_realtime
    let r = client
        .post(format!("{admin_base}/api/voice/mode"))
        .bearer_auth("test-admin-token")
        .json(&json!({ "mode": "codex_realtime" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["voice"]["pipeline_mode"], "codex_realtime");

    // Valid switch back to local
    let r = client
        .post(format!("{admin_base}/api/voice/mode"))
        .bearer_auth("test-admin-token")
        .json(&json!({ "mode": "local" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["voice"]["pipeline_mode"], "local");

    // Invalid mode -> 400 Bad Request
    let r = client
        .post(format!("{admin_base}/api/voice/mode"))
        .bearer_auth("test-admin-token")
        .json(&json!({ "mode": "bogus_mode" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);

    // Demo mode guard -> 409 Conflict
    let r = client
        .post(format!("{admin_base}/api/voice/mode?demo=degraded"))
        .bearer_auth("test-admin-token")
        .json(&json!({ "mode": "codex_realtime" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);

    server.stop().await;
    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_no_speech_and_post_stop_watchdog() {
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(vec![], "привет из фолбэка");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        vad_no_speech_timeout_sec: 0.06,
        codex_realtime_idle_timeout_sec: 0.05,
        codex_realtime_fallback_local: true,
        ..VoiceConfig::default()
    })
    .await;

    // 1. False wake word (silence only) -> no-speech watchdog returns to Idle without Whisper STT
    let (_ev_tx1, ev_rx1) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx1).await;
    fsm.begin_realtime_turn_for_test(&vec![0u8; 3200]).await;
    assert_eq!(fsm.state(), FsmState::Listening);

    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 0);

    // 2. Speech frames followed by handle_stop(false) with no model response and fallback enabled -> falls back to local STT+TTS
    let (_ev_tx2, ev_rx2) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx2).await;
    let loud_pcm: Vec<u8> = [0x00u8, 0x10u8].repeat(1600); // amplitude ~4096 >= 500
    fsm.begin_realtime_turn_for_test(&loud_pcm).await;
    assert_eq!(fsm.state(), FsmState::Listening);

    fsm.handle_stop(false).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 1);
    assert!(
        !station.announces.lock().await.is_empty(),
        "expected local TTS announce after fallback"
    );
    let snap = store.snapshot(None, None, false);
    assert_eq!(snap["voice"]["realtime_status"], "fallback");
    assert!(snap["voice"]["realtime_last_fallback_reason"].is_string());

    // 3. Speech frames followed by handle_stop(false) with fallback disabled -> returns to Idle without Whisper STT
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        vad_no_speech_timeout_sec: 0.06,
        codex_realtime_idle_timeout_sec: 0.05,
        codex_realtime_fallback_local: false,
        ..VoiceConfig::default()
    })
    .await;
    let (_ev_tx3, ev_rx3) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx3).await;
    fsm.begin_realtime_turn_for_test(&loud_pcm).await;
    fsm.handle_stop(false).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 1);

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_status_connecting_until_connected_and_error_fallback_dedup() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(vec![], "тест фолбэка");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        vad_no_speech_timeout_sec: 0.08,
        codex_realtime_idle_timeout_sec: 0.05,
        codex_realtime_fallback_local: true,
        ..VoiceConfig::default()
    })
    .await;

    // 1. realtime_status stays "connecting" until RealtimeEvent::Connected arrives
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    store.update_voice(|v| v.realtime_status = "connecting".to_string());
    let loud_pcm: Vec<u8> = [0x00u8, 0x10u8].repeat(1600);
    fsm.begin_realtime_turn_for_test(&loud_pcm).await;
    assert_eq!(
        store.snapshot(None, None, false)["voice"]["realtime_status"],
        "connecting"
    );

    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        store.snapshot(None, None, false)["voice"]["realtime_status"],
        "connected"
    );

    // 2. RealtimeEvent::Error during active turn falls back once; subsequent handle_stop(false) / watchdog does not duplicate STT
    ev_tx
        .send(RealtimeEvent::Error(
            "WebRTC ICE/DTLS connect timeout after 7000ms".to_string(),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    fsm.handle_stop(false).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 1);
    assert!(
        !station.announces.lock().await.is_empty(),
        "expected local TTS announce after fallback"
    );
    let snap = store.snapshot(None, None, false);
    assert_eq!(snap["voice"]["realtime_status"], "fallback");
    assert_eq!(
        snap["voice"]["realtime_last_fallback_reason"],
        "WebRTC ICE/DTLS connect timeout after 7000ms"
    );

    // 3. RealtimeEvent::Error while Idle sets realtime_status = "error"
    let (ev_tx2, ev_rx2) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx2).await;
    ev_tx2
        .send(RealtimeEvent::Error("WebRTC ICE disconnected".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let snap2 = store.snapshot(None, None, false);
    assert_eq!(snap2["voice"]["realtime_status"], "error");
    assert_eq!(
        snap2["voice"]["realtime_last_fallback_reason"],
        "WebRTC ICE disconnected"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_followup_cancellation_and_idle_reset() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig {
            follow_up_timeout_sec: 0.08,
            ..DialogueConfig::default()
        },
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        ..VoiceConfig::default()
    })
    .await;

    // 1. User speaks during FollowUp -> followup_task is cancelled, utterance continues past 0.08s
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; 1920],
            peak: 1500,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone("Уточнить?".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(fsm.state(), FsmState::FollowUp);

    // UserTranscriptDelta cancels FollowUp timer
    ev_tx
        .send(RealtimeEvent::UserTranscriptDelta("Да, ".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    // Must still be in FollowUp (NOT timed out to Idle!)
    assert_eq!(fsm.state(), FsmState::FollowUp);

    // 2. FollowUp timeout returns to Idle and clears realtime_turn_active;
    //    while the realtime session is still active in Idle, a proactive AssistantAudioChunk IS accepted,
    //    and once the realtime session is closed/inactive, a late chunk is ignored.
    let (ev_tx2, ev_rx2) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx2).await;
    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx2
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; 1920],
            peak: 1500,
        })
        .unwrap();
    ev_tx2
        .send(RealtimeEvent::AssistantTurnDone("Ещё?".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(130)).await;
    assert_eq!(fsm.state(), FsmState::Idle);

    // Active realtime session in Idle accepts proactive post-delegation audio without send_stt_end
    let announces_before = station.announces.lock().await.len();
    let stt_ends_before = station.stt_ends.load(Ordering::SeqCst);
    ev_tx2
        .send(RealtimeEvent::DelegationStarted {
            step_id: "del-1".to_string(),
        })
        .unwrap();
    ev_tx2
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; 1920],
            peak: 2000,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(station.announces.lock().await.len(), announces_before + 1);
    assert_eq!(station.stt_ends.load(Ordering::SeqCst), stt_ends_before);
    ev_tx2
        .send(RealtimeEvent::AssistantTurnDone("Готово.".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(fsm.state(), FsmState::Idle);

    // After realtime session closes, no active session remains
    ev_tx2.send(RealtimeEvent::Closed(None)).unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(
        store.snapshot(None, None, false)["voice"]["realtime_status"],
        "inactive"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_midstream_error_after_audio_started() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let station = SpyStation::new(Duration::from_millis(80));
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig {
            follow_up_timeout_sec: 0.5,
            ..DialogueConfig::default()
        },
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;

    ev_tx
        .send(RealtimeEvent::AssistantTranscriptDelta(
            "Хочешь продолжить?".to_string(),
        ))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; 1920],
            peak: 1500,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(fsm.state(), FsmState::Speaking);

    // Mid-stream error after audio started: must abort clip & announce_task and return to Idle (NOT FollowUp)
    ev_tx
        .send(RealtimeEvent::Error("mid-stream RTP failure".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;

    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(publisher.aborted.lock().await.len(), 1);
    assert_eq!(
        store.snapshot(None, None, false)["voice"]["realtime_status"],
        "fallback"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_proactive_delegated_reply_and_idle_deferral() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let station = SpyStation::new(Duration::from_millis(30));
    let publisher = SpyPublisher::new();
    let duck_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let duck_events_cb = Arc::clone(&duck_events);

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        Some(Arc::new(move |active| {
            let log = Arc::clone(&duck_events_cb);
            Box::pin(async move {
                log.lock().await.push(active);
            })
        })),
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 0.06,
        codex_realtime_fallback_local: false,
        ..VoiceConfig::default()
    })
    .await;

    // Ensure voice_thread_id is initialized ("thr_1") asynchronously
    let _ = fsm.handle_wake_or_start(true).await;
    for _ in 0..40 {
        if fsm.voice_thread_id().await.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.voice_thread_id().await.as_deref(), Some("thr_1"));

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();

    // 1. Filler turn completes and returns to Idle
    ev_tx
        .send(RealtimeEvent::AssistantTranscriptDelta(
            "Понял, сейчас посмотрю.".to_string(),
        ))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; 1920],
            peak: 1500,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Понял, сейчас посмотрю.".to_string(),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fsm.state(), FsmState::Idle);

    // 2. Background delegation starts on thr_1 -> idle teardown must be deferred!
    transport.emit_delta("thr_1", "turn_bg", "internal").await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        store.snapshot(None, None, false)["voice"]["realtime_status"],
        "connected",
        "realtime session must not be closed while delegation is in flight"
    );

    // 3. Proactive/deferred response arrives while FSM is Idle
    let stt_ends_before = station.stt_ends.load(Ordering::SeqCst);
    let announces_before = station.announces.lock().await.len();
    duck_events.lock().await.clear();

    ev_tx
        .send(RealtimeEvent::AssistantTranscriptDelta(
            "Завтра в Москве +18.".to_string(),
        ))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![2u8; 1920],
            peak: 1800,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    assert_eq!(fsm.state(), FsmState::Speaking);
    assert!(duck_events.lock().await.contains(&true));

    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Завтра в Москве +18.".to_string(),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(station.announces.lock().await.len(), announces_before + 1);
    assert_eq!(
        station.stt_ends.load(Ordering::SeqCst),
        stt_ends_before,
        "proactive Idle reply must NOT call send_stt_end"
    );

    let snap = store.snapshot(None, None, false);
    let transcripts = snap["dialogue"]["transcript"].as_array().unwrap();
    let assistant_msgs: Vec<&str> = transcripts
        .iter()
        .filter(|t| t["role"] == "assistant")
        .filter_map(|t| t["text"].as_str())
        .collect();
    assert_eq!(
        assistant_msgs,
        vec!["Понял, сейчас посмотрю.", "Завтра в Москве +18."]
    );

    // Duplicate AssistantTurnDone arriving in Idle after return_to_idle must NOT log a second transcript
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Завтра в Москве +18.".to_string(),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let dup_count = store.snapshot(None, None, false)["dialogue"]["transcript"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["role"] == "assistant")
        .count();
    assert_eq!(dup_count, 2);

    // 4. Delegation completes -> idle teardown is now allowed to close session
    transport.emit_completed("thr_1", "turn_bg", None).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        store.snapshot(None, None, false)["voice"]["realtime_status"],
        "inactive"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_isolates_on_codex_callbacks() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_fallback_local: false,
        ..VoiceConfig::default()
    })
    .await;

    let _ = fsm.handle_wake_or_start(true).await;
    for _ in 0..40 {
        if fsm.voice_thread_id().await.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.voice_thread_id().await.as_deref(), Some("thr_1"));

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();

    // Simulate background Codex thread activity on the same voice_thread_id ("thr_1")
    transport.emit_delta("thr_1", "turn_bg", "LEAKED_DELTA ").await;
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "method": "item/completed",
        "params": {
            "threadId": "thr_1",
            "turnId": "turn_bg",
            "item": { "type": "agentMessage", "text": "LEAKED_AGENT_MSG" }
        }
    }));
    transport.emit_completed("thr_1", "turn_bg", None).await;
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Now realtime speaks its own response
    ev_tx
        .send(RealtimeEvent::AssistantTranscriptDelta(
            "Чистый ответ.".to_string(),
        ))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; 1920],
            peak: 1500,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone("Чистый ответ.".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    let snap = store.snapshot(None, None, false);
    let transcripts = snap["dialogue"]["transcript"].as_array().unwrap();
    let assistant_msgs: Vec<&str> = transcripts
        .iter()
        .filter(|t| t["role"] == "assistant")
        .filter_map(|t| t["text"].as_str())
        .collect();
    assert_eq!(assistant_msgs, vec!["Чистый ответ."]);

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_ambient_noise_false_wake_while_not_connected_returns_idle() {
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(
        vec![
            engram_core::ml_client::VadDecision {
                state: VadState::WaitingSpeech,
                speech_prob: 0.05,
                should_finalize: false,
                reason: String::new(),
            };
            8
        ],
        "не должно вызываться",
    );
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        vad_no_speech_timeout_sec: 0.06,
        codex_realtime_idle_timeout_sec: 0.05,
        codex_realtime_fallback_local: true,
        ..VoiceConfig::default()
    })
    .await;

    // Attach event stream without sending RealtimeEvent::Connected (!realtime_connected)
    let (_ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;

    // Ambient room noise: 50 <= peak (~100) < 500 (even with 3x gain -> 300 < 500), >= 3200 bytes
    let ambient_pcm: Vec<u8> = 100i16.to_le_bytes().repeat(1600);
    fsm.begin_realtime_turn_for_test(&ambient_pcm).await;
    assert_eq!(fsm.state(), FsmState::Listening);

    tokio::time::sleep(Duration::from_millis(140)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 0);

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_connected_speech_silent_realtime_without_stop_fallback() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(vec![], "фолбэк без stop");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        vad_no_speech_timeout_sec: 0.06,
        codex_realtime_idle_timeout_sec: 0.05,
        codex_realtime_fallback_local: true,
        ..VoiceConfig::default()
    })
    .await;

    // 1. Connected + speech detected + silent Realtime (no handle_stop(false)) + fallback enabled
    let (ev_tx1, ev_rx1) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx1).await;
    ev_tx1.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        store.snapshot(None, None, false)["voice"]["realtime_status"],
        "connected"
    );

    let loud_pcm: Vec<u8> = [0x00u8, 0x10u8].repeat(1600); // amplitude ~4096 >= 500
    fsm.begin_realtime_turn_for_test(&loud_pcm).await;
    assert_eq!(fsm.state(), FsmState::Listening);

    // Wait for watchdog without calling handle_stop(false)
    tokio::time::sleep(Duration::from_millis(260)).await;
    assert_ne!(fsm.state(), FsmState::Listening);
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 1);
    assert!(
        !station.announces.lock().await.is_empty(),
        "expected local TTS announce after connected no-response fallback"
    );
    let snap1 = store.snapshot(None, None, false);
    assert_eq!(snap1["voice"]["realtime_status"], "connected");
    assert!(!ev_tx1.is_closed(), "Connected watchdog fallback must keep WebRTC session alive");
    assert_eq!(
        snap1["voice"]["realtime_last_fallback_reason"],
        "realtime_connected_no_response_timeout"
    );

    // 2. Connected + speech detected + silent Realtime (no handle_stop(false)) + fallback disabled -> returns cleanly to Idle
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        vad_no_speech_timeout_sec: 0.06,
        codex_realtime_idle_timeout_sec: 0.05,
        codex_realtime_fallback_local: false,
        ..VoiceConfig::default()
    })
    .await;
    let (ev_tx2, ev_rx2) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx2).await;
    ev_tx2.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    fsm.begin_realtime_turn_for_test(&loud_pcm).await;
    assert_eq!(fsm.state(), FsmState::Listening);

    tokio::time::sleep(Duration::from_millis(160)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 1);

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_watchdog_silero_vad_confirms_quiet_speech_fallback() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use engram_core::ml_client::VadDecision;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(
        vec![VadDecision {
            state: VadState::Speaking,
            speech_prob: 0.85,
            should_finalize: false,
            reason: String::new(),
        }],
        "тихая речь подтверждена vad",
    );
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        vad_no_speech_timeout_sec: 0.06,
        codex_realtime_idle_timeout_sec: 0.05,
        codex_realtime_fallback_local: true,
        codex_realtime_input_gain: 3.0,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Quiet speech: raw_peak=120 -> boosted_peak=360 < 500, >= 3200 bytes
    let quiet_speech_pcm: Vec<u8> = 120i16.to_le_bytes().repeat(1600);
    fsm.begin_realtime_turn_for_test(&quiet_speech_pcm).await;
    assert_eq!(fsm.state(), FsmState::Listening);

    tokio::time::sleep(Duration::from_millis(260)).await;
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 1);
    assert!(
        !ml.vad_resets.lock().await.is_empty(),
        "expected Silero VAD probe session reset"
    );
    assert!(
        !station.announces.lock().await.is_empty(),
        "expected local TTS announce after Silero VAD confirmed quiet speech"
    );
    let snap = store.snapshot(None, None, false);
    assert_eq!(snap["voice"]["realtime_status"], "connected");
    assert!(!ev_tx.is_closed(), "Connected watchdog fallback must keep WebRTC session alive");
    assert!(snap["voice"]["realtime_last_fallback_reason"].is_string());

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_watchdog_silero_vad_rejects_quiet_noise_returns_idle() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use engram_core::ml_client::VadDecision;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(
        vec![
            VadDecision {
                state: VadState::WaitingSpeech,
                speech_prob: 0.08,
                should_finalize: false,
                reason: String::new(),
            },
            VadDecision {
                state: VadState::WaitingSpeech,
                speech_prob: 0.06,
                should_finalize: false,
                reason: String::new(),
            },
            VadDecision {
                state: VadState::WaitingSpeech,
                speech_prob: 0.04,
                should_finalize: false,
                reason: String::new(),
            },
            VadDecision {
                state: VadState::NoSpeechTimeout,
                speech_prob: 0.02,
                should_finalize: true,
                reason: "no_speech_timeout".into(),
            },
        ],
        "не должно вызываться",
    );
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        vad_no_speech_timeout_sec: 0.06,
        codex_realtime_idle_timeout_sec: 0.05,
        codex_realtime_fallback_local: true,
        codex_realtime_input_gain: 3.0,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Quiet background noise: raw_peak=120 -> boosted_peak=360 < 500, >= 3200 bytes
    let quiet_noise_pcm: Vec<u8> = 120i16.to_le_bytes().repeat(1600);
    fsm.begin_realtime_turn_for_test(&quiet_noise_pcm).await;
    assert_eq!(fsm.state(), FsmState::Listening);

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 0);
    assert!(
        !ml.vad_resets.lock().await.is_empty(),
        "expected Silero VAD probe session reset"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_live_thinking_streaming_and_abort_clear() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use engram_core::state::{ThinkingStepKind, ThinkingStepStatus};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();
    let ml = FakeMl::new(vec![], "unused");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 10.0,
        codex_realtime_fallback_local: false,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;

    let pcm: Vec<u8> = 500i16.to_le_bytes().repeat(160);
    fsm.begin_realtime_turn_for_test(&pcm).await;

    ev_tx
        .send(RealtimeEvent::UserTranscriptDone("Какая погода в Москве?".into()))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::StepStarted {
            step_id: "ws-1".into(),
            kind: ThinkingStepKind::Tool,
            label: "Поиск в сети".into(),
            detail: Some("«погода в Москве»".into()),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;

    let snap_tool = store.active_turn_snapshot().expect("active turn during tool");
    assert_eq!(snap_tool.phase, "calling_tool");
    assert_eq!(snap_tool.steps.len(), 1);
    assert_eq!(snap_tool.steps[0].label, "Поиск в сети");
    assert_eq!(snap_tool.steps[0].status, ThinkingStepStatus::Running);

    ev_tx
        .send(RealtimeEvent::StepCompleted {
            step_id: "ws-1".into(),
            kind: ThinkingStepKind::Tool,
            label: "Поиск в сети".into(),
            detail: Some("«погода в Москве»".into()),
            is_failed: false,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::ReasoningDelta("Найдена температура +5.".into()))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTranscriptDelta("Сейчас в Москве ".into()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;

    let snap_reply = store.active_turn_snapshot().expect("active turn during delta");
    assert_eq!(snap_reply.phase, "responding");
    assert_eq!(snap_reply.partial_reply, "Сейчас в Москве ");
    assert_eq!(snap_reply.reasoning_text, "Найдена температура +5.");

    ev_tx
        .send(RealtimeEvent::AssistantTurnDone("Сейчас в Москве +5 градусов.".into()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    assert!(store.active_turn_snapshot().is_none(), "active_turn must clear on AssistantTurnDone");
    let snap = store.snapshot(None, None, false);
    let transcript = snap["dialogue"]["transcript"].as_array().unwrap();
    let last = transcript.last().expect("assistant transcript entry");
    assert_eq!(last["role"], "assistant");
    assert_eq!(last["text"], "Сейчас в Москве +5 градусов.");
    assert_eq!(last["reasoning_summary"], "Найдена температура +5.");
    assert!(!last["thinking"].as_array().unwrap().is_empty());

    // Verify error/abort path clears active_turn
    fsm.begin_realtime_turn_for_test(&pcm).await;
    ev_tx
        .send(RealtimeEvent::AssistantTranscriptDelta("Частичный".into()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(store.active_turn_snapshot().is_some());

    ev_tx
        .send(RealtimeEvent::Error("simulated error".into()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(store.active_turn_snapshot().is_none(), "active_turn must clear on Error");

    codex.stop().await;
}

#[tokio::test]
async fn test_codex_realtime_local_pause_after_audio_chunk_and_fallback_in_turn_done() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::fsm::{AudioClipPublisher, MediaCommandCallback, StationBridge};

    #[derive(Default)]
    struct RtPauseStation {
        stt_ends: Mutex<Vec<String>>,
        announces: Mutex<Vec<(String, bool)>>,
    }

    #[async_trait]
    impl StationBridge for RtPauseStation {
        async fn send_run_start(&self) {}
        async fn send_stt_end(&self, text: &str) {
            self.stt_ends.lock().await.push(text.to_string());
        }
        async fn send_run_end(&self) {}
        async fn announce(&self, media_url: &str, _text: &str, start_conv: bool, _t: Duration) -> bool {
            tokio::time::sleep(Duration::from_millis(120)).await;
            self.announces.lock().await.push((media_url.to_string(), start_conv));
            true
        }
    }

    #[derive(Default)]
    struct TrackingPublisher {
        stream_chunks: Mutex<Vec<Vec<u8>>>,
        aborted_clips: Mutex<Vec<String>>,
        finished_clips: Mutex<Vec<String>>,
        seq: AtomicUsize,
    }

    #[async_trait]
    impl AudioClipPublisher for TrackingPublisher {
        fn create_stream_clip(&self, _sample_rate: u32) -> (String, String) {
            let id = format!("rt-pause-{}", self.seq.fetch_add(1, Ordering::SeqCst) + 1);
            let url = format!("http://127.0.0.1:8095/tts/{id}.wav");
            (id, url)
        }
        async fn push_pcm_chunk(&self, _clip_id: &str, pcm16: Vec<u8>) {
            self.stream_chunks.lock().await.push(pcm16);
        }
        async fn finish_clip(&self, clip_id: &str) {
            self.finished_clips.lock().await.push(clip_id.to_string());
        }
        async fn abort_clip(&self, clip_id: &str) {
            self.aborted_clips.lock().await.push(clip_id.to_string());
        }
        fn create_static_wav_clip(&self, _pcm16: &[u8], _sr: u32) -> (String, String) {
            let id = format!("rt-static-{}", self.seq.fetch_add(1, Ordering::SeqCst) + 1);
            let url = format!("http://127.0.0.1:8095/tts/{id}.wav");
            (id, url)
        }
    }

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();
    let station = Arc::new(RtPauseStation::default());
    let publisher = Arc::new(TrackingPublisher::default());
    let local_cmds: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let ducking_cleared = Arc::new(AtomicBool::new(false));

    let local_cmds_cb = Arc::clone(&local_cmds);
    let ducking_cleared_cb = Arc::clone(&ducking_cleared);
    let on_local_cmd: MediaCommandCallback = Arc::new(move |cmd| {
        let local_cmds_cb = Arc::clone(&local_cmds_cb);
        let ducking_cleared_cb = Arc::clone(&ducking_cleared_cb);
        Box::pin(async move {
            local_cmds_cb.lock().await.push(cmd.action);
            ducking_cleared_cb.store(true, Ordering::SeqCst);
            true
        })
    });

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        Some(on_local_cmd),
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 1.0,
        ..VoiceConfig::default()
    })
    .await;

    // Case 1: AssistantAudioChunk arrives BEFORE UserTranscriptDone("Поставь на паузу")
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;

    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 1500,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(fsm.state(), FsmState::Speaking);

    ev_tx
        .send(RealtimeEvent::UserTranscriptDone(
            "Поставь на паузу".to_string(),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(*local_cmds.lock().await, vec!["pause"]);
    assert!(ducking_cleared.load(Ordering::SeqCst));
    assert_eq!(publisher.aborted_clips.lock().await.len(), 1);
    assert_eq!(fsm.state(), FsmState::Idle);

    // Case 2: Fallback interception in AssistantTurnDone when UserTranscriptDone did not arrive
    local_cmds.lock().await.clear();
    ducking_cleared.store(false, Ordering::SeqCst);
    let (ev_tx2, ev_rx2) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx2).await;
    fsm.begin_realtime_turn_for_test(&[]).await;

    ev_tx2
        .send(RealtimeEvent::UserTranscriptDelta("Поставь ".to_string()))
        .unwrap();
    ev_tx2
        .send(RealtimeEvent::UserTranscriptDelta("на паузу".to_string()))
        .unwrap();
    ev_tx2
        .send(RealtimeEvent::AssistantTranscriptDone("Пауза.".to_string()))
        .unwrap();
    ev_tx2
        .send(RealtimeEvent::AssistantTurnDone("Пауза.".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;

    assert_eq!(*local_cmds.lock().await, vec!["pause"]);
    assert!(ducking_cleared.load(Ordering::SeqCst));
    assert_eq!(fsm.state(), FsmState::Idle);
}

#[tokio::test]
async fn test_continuous_dialogue_local_multiturn_and_laconic_close() {
    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(codex.start().await.unwrap());

    let ml = FakeMl::new(vec![], "Расскажи про квантовые компьютеры");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        ml.clone(),
        codex.clone(),
        station.clone(),
        publisher.clone(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.handle_wake_or_start(true).await;
    fsm.handle_transcribed_text("Расскажи про квантовые компьютеры")
        .await;

    // Emit [[D:CONT]] split across chunks, followed by informative sentence without '?'
    transport.emit_delta("thr_1", "trn_1", "[[D:").await;
    transport
        .emit_delta(
            "thr_1",
            "trn_1",
            "CONT]] Квантовые компьютеры используют кубиты.",
        )
        .await;
    transport.emit_completed("thr_1", "trn_1", None).await;
    for _ in 0..40 {
        if fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Zero [[D:...]] leakage into TTS or transcript
    let spoken = ml.spoken.lock().await.clone();
    assert!(!spoken.is_empty());
    assert!(spoken.iter().all(|s| !s.contains("[[D:")));
    let snap = store.snapshot(None, None, false);
    let transcript_json = snap["dialogue"]["transcript"].to_string();
    assert!(!transcript_json.contains("[[D:"));

    // Main announce had start_conversation=true directly (no 50ms silent WAV fallback!)
    let announces = station.announces.lock().await.clone();
    assert_eq!(announces.len(), 1);
    assert!(announces[0].2);
    assert_eq!(fsm.state(), FsmState::FollowUp);

    // Turn 2 without wake word: polite closing -> laconic ack with start_conversation=false -> Idle
    fsm.handle_transcribed_text("понял, спасибо").await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let announces_after = station.announces.lock().await.clone();
    assert_eq!(announces_after.len(), 2);
    assert!(!announces_after[1].2);
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(station.run_ends.load(Ordering::SeqCst) >= 1);
    assert_eq!(fsm.voice_thread_id().await.as_deref(), Some("thr_1"));
}

#[tokio::test]
async fn test_continuous_dialogue_dynamic_silent_timeout() {
    use engram_core::config::DialogueRuntimeSettings;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(codex.start().await.unwrap());

    let ml = FakeMl::new(vec![], "привет");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        ml.clone(),
        codex.clone(),
        station.clone(),
        publisher.clone(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        follow_up_min_sec: 0.15,
        follow_up_base_sec: 0.20,
        follow_up_max_sec: 0.35,
        ..DialogueRuntimeSettings::default()
    })
    .await;

    fsm.handle_wake_or_start(true).await;
    fsm.handle_transcribed_text("Как дела").await;
    transport
        .emit_delta("thr_1", "trn_1", "[[D:CONT]] Всё отлично, работаю в штатном режиме.")
        .await;
    transport.emit_completed("thr_1", "trn_1", None).await;
    for _ in 0..40 {
        if fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);

    let spoken_before = ml.spoken.lock().await.len();
    for _ in 0..50 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(station.run_ends.load(Ordering::SeqCst) >= 1);
    assert_eq!(ml.spoken.lock().await.len(), spoken_before);
}

#[tokio::test]
async fn test_continuous_dialogue_tier2_noise_rejection_in_followup() {
    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(codex.start().await.unwrap());

    let ml = FakeMl::new(
        vec![
            VadDecision {
                state: VadState::SpeechEnded,
                speech_prob: 0.9,
                should_finalize: true,
                reason: "silence_end".into(),
            },
            VadDecision {
                state: VadState::SpeechEnded,
                speech_prob: 0.9,
                should_finalize: true,
                reason: "silence_end".into(),
            },
        ],
        "ээ",
    );
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        ml.clone(),
        codex.clone(),
        station.clone(),
        publisher.clone(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.handle_wake_or_start(true).await;
    fsm.handle_transcribed_text("Расскажи факт").await;
    transport
        .emit_delta("thr_1", "trn_1", "[[D:CONT]] Земля вращается вокруг Солнца.")
        .await;
    transport.emit_completed("thr_1", "trn_1", None).await;
    for _ in 0..40 {
        if fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);

    let turn_starts_before = transport
        .sent
        .lock()
        .await
        .iter()
        .filter(|m| m.get("method").and_then(|v| v.as_str()) == Some("turn/start"))
        .count();
    let spoken_before = ml.spoken.lock().await.len();

    // 1st filler in FollowUp -> silently ignored, stays in FollowUp AND re-opens mic via silent WAV
    fsm.handle_audio_frame(&vec![100u8; 1024]).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fsm.state(), FsmState::FollowUp);
    let anns_after_retry = station.announces.lock().await.clone();
    assert_eq!(anns_after_retry.len(), 2);
    assert!(anns_after_retry[1].2);

    // 2nd filler in FollowUp -> silently closes to Idle without Codex or error TTS
    fsm.handle_audio_frame(&vec![100u8; 1024]).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(station.run_ends.load(Ordering::SeqCst) >= 1);

    let turn_starts_after = transport
        .sent
        .lock()
        .await
        .iter()
        .filter(|m| m.get("method").and_then(|v| v.as_str()) == Some("turn/start"))
        .count();
    assert_eq!(turn_starts_after, turn_starts_before);
    assert_eq!(ml.spoken.lock().await.len(), spoken_before);
}

#[tokio::test]
async fn test_continuous_dialogue_codex_realtime_transcript_preservation() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use tokio::sync::mpsc;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(codex.start().await.unwrap());

    let station = SpyStation::new(Duration::from_millis(80));
    let publisher = SpyPublisher::new();
    let ml = FakeMl::new(vec![], "");

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        ml.clone(),
        codex.clone(),
        station.clone(),
        publisher.clone(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 1.0,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;

    ev_tx
        .send(RealtimeEvent::UserTranscriptDone(
            "Расскажи про Марс".to_string(),
        ))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 1500,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(fsm.state(), FsmState::Speaking);

    // Informative reply without '?' -> must enter FollowUp (regression for bug #3!)
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Марс — четвёртая планета от Солнца.".to_string(),
        ))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);

    // Follow-up farewell in Realtime -> closes to Idle
    ev_tx
        .send(RealtimeEvent::UserTranscriptDone("спасибо, всё".to_string()))
        .unwrap();
    for _ in 0..30 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(station.run_ends.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn test_continuous_dialogue_followup_non_wake_start_preserves_state_and_vad() {
    use engram_core::config::DialogueRuntimeSettings;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(codex.start().await.unwrap());

    let ml = FakeMl::new(
        vec![VadDecision {
            state: VadState::SpeechEnded,
            speech_prob: 0.9,
            should_finalize: true,
            reason: "silence_end".into(),
        }],
        "ээ",
    );
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        ml.clone(),
        codex.clone(),
        station.clone(),
        publisher.clone(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        follow_up_min_sec: 0.25,
        follow_up_base_sec: 0.30,
        follow_up_max_sec: 0.45,
        follow_up_vad_threshold: 0.57,
        follow_up_vad_min_speech_ms: 240,
        ..DialogueRuntimeSettings::default()
    })
    .await;

    fsm.handle_wake_or_start(true).await;
    fsm.handle_transcribed_text("Привет").await;
    transport
        .emit_delta("thr_1", "trn_1", "[[D:CONT]] Привет, чем занят?")
        .await;
    transport.emit_completed("thr_1", "trn_1", None).await;
    for _ in 0..40 {
        if fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);

    let resets_before = ml.vad_reset_opts.lock().await.len();
    // Pulsar opens follow-up mic with wake_word_phrase="" -> is_wake_word=false
    fsm.handle_wake_or_start(false).await;
    assert_eq!(fsm.state(), FsmState::FollowUp);

    let opts = ml.vad_reset_opts.lock().await.clone();
    assert_eq!(opts.len(), resets_before + 1);
    let last_opts = opts.last().unwrap().1;
    assert_eq!(last_opts.threshold, Some(0.57));
    assert_eq!(last_opts.min_speech_ms, Some(240));

    // Running followup_task must still fire cleanly on silence
    for _ in 0..60 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(station.run_ends.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn test_continuous_dialogue_mid_dialogue_local_command_reopens_mic() {
    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(codex.start().await.unwrap());

    let ml = FakeMl::new(vec![], "");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let local_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
    let local_cmds_cb = Arc::clone(&local_cmds);

    let on_local_cmd: engram_core::dialogue::fsm::MediaCommandCallback = Arc::new(move |cmd| {
        let cb = Arc::clone(&local_cmds_cb);
        Box::pin(async move {
            cb.lock().await.push(cmd.action);
            true
        })
    });

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        ml.clone(),
        codex.clone(),
        station.clone(),
        publisher.clone(),
        Some(on_local_cmd),
        None,
        None,
        true,
    )
    .await;

    // 1. One-shot local command from IDLE (turn_count == 1) -> closes to Idle
    fsm.handle_wake_or_start(true).await;
    fsm.handle_transcribed_text("тише").await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(*local_cmds.lock().await, vec!["volume"]);

    // 2. Mid-dialogue local command (turn_count > 1) -> stays in FollowUp & re-opens mic
    fsm.handle_wake_or_start(true).await;
    fsm.handle_transcribed_text("Расскажи новость").await;
    transport
        .emit_delta("thr_1", "trn_1", "[[D:CONT]] Сегодня отличная погода.")
        .await;
    transport.emit_completed("thr_1", "trn_1", None).await;
    for _ in 0..40 {
        if fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);

    let announces_before = station.announces.lock().await.len();
    fsm.handle_transcribed_text("тише").await;
    assert_eq!(fsm.state(), FsmState::FollowUp);
    let announces_after = station.announces.lock().await.clone();
    assert_eq!(announces_after.len(), announces_before + 1);
    assert!(announces_after.last().unwrap().2);
}

#[tokio::test]
async fn test_continuous_dialogue_codex_realtime_tier2_retry_rearms_followup_timer() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use tokio::sync::mpsc;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(codex.start().await.unwrap());

    let station = SpyStation::new(Duration::from_millis(30));
    let publisher = SpyPublisher::new();
    let ml = FakeMl::new(vec![], "");

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        ml.clone(),
        codex.clone(),
        station.clone(),
        publisher.clone(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        follow_up_min_sec: 2.6,
        follow_up_base_sec: 2.8,
        follow_up_max_sec: 3.0,
        ..DialogueRuntimeSettings::default()
    })
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 1.0,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;

    ev_tx
        .send(RealtimeEvent::UserTranscriptDone("Привет".to_string()))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 1500,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Привет! Чем могу заняться?".to_string(),
        ))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);

    // UserTranscriptDelta cancels followup_task, then UserTranscriptDone("ээ") triggers Tier 2 retry (rem > 2.5s)
    ev_tx
        .send(RealtimeEvent::UserTranscriptDelta("ээ".to_string()))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::UserTranscriptDone("ээ".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(fsm.state(), FsmState::FollowUp);

    // Re-armed followup_task must fire cleanly on subsequent silence (~3.0s)
    for _ in 0..70 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(station.run_ends.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn test_realtime_handle_stop_true_preserves_session() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 10.0,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    // 0 frames sent before abort=true: session buffer is clean so warm session can stay alive.
    fsm.begin_realtime_turn_for_test(&[]).await;
    assert_eq!(fsm.state(), FsmState::Listening);

    // VoiceStop(abort=true) must reset turn to Idle WITHOUT closing the realtime event stream
    fsm.handle_stop(true).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(!ev_tx.is_closed(), "Realtime session event stream must stay alive after handle_stop(true)");

    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        store.snapshot(None, None, false)["voice"]["realtime_status"],
        "connected"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_nonblocking_wake_and_stop_during_connect() {
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(vec![], "");
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_fallback_local: true,
        ..VoiceConfig::default()
    })
    .await;

    // handle_wake_or_start must return immediately without awaiting SDP/ICE
    let t0 = std::time::Instant::now();
    let res = fsm.handle_wake_or_start(true).await;
    assert_eq!(res, Some(0));
    assert!(
        t0.elapsed() < Duration::from_millis(100),
        "handle_wake_or_start blocked for {:?}",
        t0.elapsed()
    );
    assert_eq!(fsm.state(), FsmState::Listening);

    // Audio arrives while async connect is still in flight, followed by VoiceStop(true)
    fsm.handle_audio_frame(&vec![10u8; 3200]).await;
    fsm.handle_stop(true).await;
    assert_eq!(fsm.state(), FsmState::Idle);

    // Simulate SDP failure arriving after VoiceStop(true)
    let _ = transport.tx_in.send(Some(json!({
        "jsonrpc": "2.0",
        "method": "thread/realtime/error",
        "params": { "threadId": "thr_1", "message": "cancelled" }
    })));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 0);

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_nonfatal_error_keeps_session_fatal_closes() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(vec![], "");
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_fallback_local: false,
        codex_realtime_idle_timeout_sec: 10.0,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;

    // Non-fatal moderation error must reset turn to Idle and keep event stream open
    ev_tx
        .send(RealtimeEvent::Error(
            "The generation was stopped due to moderation.".to_string(),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 0);
    assert!(!ev_tx.is_closed(), "Non-fatal error must keep session alive");

    // Fatal transport error must close the session
    ev_tx
        .send(RealtimeEvent::Error("WebRTC ICE disconnected".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(ev_tx.is_closed(), "Fatal error must close session");

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_barge_in_preserves_session() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        SpyStation::new(Duration::from_millis(200)),
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;

    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 1500,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(fsm.state(), FsmState::Speaking);

    // Barge-in during Speaking must abort clip, enter Listening, and keep realtime stream alive
    fsm.handle_wake_or_start(true).await;
    assert_eq!(fsm.state(), FsmState::Listening);
    assert_eq!(publisher.aborted.lock().await.len(), 1);
    assert!(!ev_tx.is_closed(), "Barge-in must not kill realtime session");

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_watchdog_vad_unconfirmed_keeps_session_no_fallback() {
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use engram_core::ml_client::{VadDecision, VadState};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    // Silero VAD says WaitingSpeech (vad_confirmed=false) for all chunks
    let ml = FakeMl::new(
        vec![
            VadDecision {
                state: VadState::WaitingSpeech,
                speech_prob: 0.05,
                should_finalize: false,
                reason: "silence".to_string(),
            };
            8
        ],
        "",
    );
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_fallback_local: true,
        vad_no_speech_timeout_sec: 0.05,
        codex_realtime_idle_timeout_sec: 10.0,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;

    // Noisy audio with raw_peak=300 (boosted_peak=900 >= 500) that previously triggered false fallback
    let mut noisy_pcm = vec![0u8; 3200];
    for chunk in noisy_pcm.chunks_exact_mut(2) {
        let b = 300i16.to_le_bytes();
        chunk[0] = b[0];
        chunk[1] = b[1];
    }
    fsm.begin_realtime_turn_for_test(&noisy_pcm).await;
    fsm.handle_stop(false).await; // arms watchdog with from_stop=true

    tokio::time::sleep(Duration::from_millis(140)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 0, "Must not run local STT fallback on noise");
    assert!(!ev_tx.is_closed(), "Watchdog with vad_confirmed=false must keep realtime session alive");

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_local_command_fast_path_no_delegation_no_dup() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let local_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
    let local_cmds_cb = Arc::clone(&local_cmds);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        Some(Arc::new(move |cmd| {
            let log = Arc::clone(&local_cmds_cb);
            Box::pin(async move {
                log.lock().await.push(cmd.action);
                true
            })
        })),
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 10.0,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;

    ev_tx
        .send(RealtimeEvent::UserTranscriptDone("пауза".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    // Local command interception intentionally stops the WebRTC session so Realtime cannot
    // race to invoke Codex MCP or deliver a late AssistantTurnDone.
    assert!(
        ev_tx.is_closed(),
        "Local command fast-path must stop active realtime session to prevent MCP double-execution"
    );
    assert_eq!(*local_cmds.lock().await, vec!["pause"]);
    assert_eq!(fsm.state(), FsmState::Idle);
    let has_turn_start = transport
        .sent
        .lock()
        .await
        .iter()
        .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("turn/start"));
    assert!(!has_turn_start, "Local command must not delegate via turn/start");

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_barge_in_ignores_response_cancel_not_active_race() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        SpyStation::new(Duration::from_millis(200)),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;

    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 1500,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(fsm.state(), FsmState::Speaking);

    // Barge-in transitions to Listening and begins receiving new user transcript
    fsm.handle_wake_or_start(true).await;
    assert_eq!(fsm.state(), FsmState::Listening);
    ev_tx
        .send(RealtimeEvent::UserTranscriptDelta("включи ".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;

    // Stale response_cancel_not_active race from previous response must be ignored cleanly
    ev_tx
        .send(RealtimeEvent::Error(
            "response_cancel_not_active: Cancellation failed: no active response found".to_string(),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    assert_eq!(fsm.state(), FsmState::Listening);
    assert!(!ev_tx.is_closed(), "Session must stay alive on ignorable cancel race");

    // Subsequent UserTranscriptDone for the active Listening turn must preserve the delta
    ev_tx
        .send(RealtimeEvent::UserTranscriptDone("включи свет".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let snap = store.snapshot(None, None, false);
    let user_msgs: Vec<_> = snap["dialogue"]["transcript"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["role"] == "user" && t["text"] == "включи свет")
        .collect();
    assert_eq!(user_msgs.len(), 1, "New turn after ignorable error must remain active");

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_barge_in_suppresses_trailing_audio_until_user_transcript() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let station = SpyStation::new(Duration::from_millis(200));
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;

    // Old response starts Speaking
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 1500,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(fsm.state(), FsmState::Speaking);
    let announces_before = station.announces.lock().await.len();

    // Barge-in enters Listening and arms trailing-audio suppression barrier
    fsm.handle_wake_or_start(true).await;
    assert_eq!(fsm.state(), FsmState::Listening);

    // Trailing AssistantAudioChunk from cancelled response must be dropped
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![2u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 1800,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(fsm.state(), FsmState::Listening);
    assert_eq!(station.announces.lock().await.len(), announces_before);

    // New UserTranscriptDone clears the suppression barrier, so new AssistantAudioChunk plays
    ev_tx
        .send(RealtimeEvent::UserTranscriptDone("привет".to_string()))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![3u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 1600,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(fsm.state(), FsmState::Speaking);
    assert_eq!(station.announces.lock().await.len(), announces_before + 1);

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_local_command_fast_path_earcon_and_followup_vs_pause() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let earcons = Arc::new(Mutex::new(Vec::<String>::new()));
    let earcons_cb = Arc::clone(&earcons);
    let local_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
    let local_cmds_cb = Arc::clone(&local_cmds);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        Some(Arc::new(move |cmd| {
            let log = Arc::clone(&local_cmds_cb);
            Box::pin(async move {
                log.lock().await.push(cmd.action);
                true
            })
        })),
        None,
        Some(Arc::new(move |name| {
            let log = Arc::clone(&earcons_cb);
            Box::pin(async move {
                log.lock().await.push(name);
            })
        })),
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 10.0,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;

    // Turn 1: regular conversational turn so turn_count becomes > 1
    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx
        .send(RealtimeEvent::UserTranscriptDone("привет".to_string()))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 1500,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone("Привет!".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Turn 2: mid-dialogue volume command -> plays cmd.earcon ("ack") and stays in FollowUp
    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx
        .send(RealtimeEvent::UserTranscriptDone("тише".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(*local_cmds.lock().await, vec!["volume"]);
    assert_eq!(*earcons.lock().await, vec!["ack"]);
    assert_eq!(
        fsm.state(),
        FsmState::FollowUp,
        "Mid-dialogue volume command must preserve FollowUp in Continuous mode"
    );
    assert!(
        ev_tx.is_closed(),
        "Mid-dialogue local command must stop the old WebRTC session before reconnecting"
    );

    // Turn 3: pause command on reconnected realtime stream -> executes pause, plays earcon, and returns to Idle
    let (ev_tx2, ev_rx2) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx2).await;
    assert_eq!(fsm.handle_wake_or_start(false).await, Some(0));
    ev_tx2
        .send(RealtimeEvent::UserTranscriptDone("пауза".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(*local_cmds.lock().await, vec!["volume", "pause"]);
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(ev_tx2.is_closed());

    codex.stop().await;
}

#[tokio::test]
async fn test_followup_silence_timeout_no_self_abort_with_yielding_ducking_and_run_end() {
    use engram_core::config::DialogueRuntimeSettings;

    struct YieldingStation {
        run_ends: AtomicUsize,
    }
    #[async_trait]
    impl StationBridge for YieldingStation {
        async fn send_run_start(&self) {}
        async fn send_stt_end(&self, _text: &str) {}
        async fn send_run_end(&self) {
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
            self.run_ends.fetch_add(1, Ordering::SeqCst);
        }
        async fn announce(&self, _url: &str, _text: &str, _start_conv: bool, _t: Duration) -> bool {
            true
        }
    }

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let station = Arc::new(YieldingStation {
        run_ends: AtomicUsize::new(0),
    });
    let ducking_off_completed = Arc::new(AtomicUsize::new(0));
    let ducking_cb_counter = Arc::clone(&ducking_off_completed);
    let on_ducking: engram_core::dialogue::fsm::DuckingCallback = Arc::new(move |active| {
        let counter = Arc::clone(&ducking_cb_counter);
        Box::pin(async move {
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
            if !active {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        })
    });

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        Some(on_ducking),
        None,
        true,
    )
    .await;

    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        follow_up_min_sec: 0.12,
        follow_up_base_sec: 0.12,
        follow_up_ask_bonus_sec: 0.0,
        follow_up_max_sec: 0.15,
        ..DialogueRuntimeSettings::default()
    })
    .await;

    fsm.handle_wake_or_start(true).await;
    fsm.handle_transcribed_text("Привет").await;
    transport
        .emit_delta("thr_1", "trn_1", "[[D:CONT]] Привет, как дела.")
        .await;
    transport.emit_completed("thr_1", "trn_1", None).await;

    for _ in 0..40 {
        if fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);

    // Wait for FollowUp SilenceTimeout to fire; yielding set_ducking(false) and send_run_end()
    // MUST BOTH run to completion without self-aborting the followup_task!
    for _ in 0..60 {
        if fsm.state() == FsmState::Idle && station.run_ends.load(Ordering::SeqCst) >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(
        ducking_off_completed.load(Ordering::SeqCst),
        1,
        "set_ducking(false) must complete without self-abort"
    );
    assert_eq!(
        station.run_ends.load(Ordering::SeqCst),
        1,
        "send_run_end() must complete without self-abort"
    );
    let snap = store.snapshot(None, None, false);
    assert_eq!(snap["dialogue"]["last_close_reason"], "silence_timeout");

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_noise_gate_ignores_spikes_and_sustained_speech_arms_bounded_watchdog() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::ml_client::{VadDecision, VadState};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    // Silero VAD reports WaitingSpeech (no speech) so watchdog returns to Idle cleanly
    let ml = FakeMl::new(
        vec![
            VadDecision {
                state: VadState::WaitingSpeech,
                speech_prob: 0.05,
                should_finalize: false,
                reason: "silence".to_string(),
            };
            64
        ],
        "",
    );
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_input_gain: 3.0,
        codex_realtime_fallback_local: false,
        vad_no_speech_timeout_sec: 0.14,
        vad_max_utterance_sec: 10.0,
        codex_realtime_idle_timeout_sec: 10.0,
        ..VoiceConfig::default()
    })
    .await;
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        follow_up_min_sec: 0.18,
        follow_up_base_sec: 0.18,
        follow_up_ask_bonus_sec: 0.0,
        follow_up_max_sec: 0.25,
        ..DialogueRuntimeSettings::default()
    })
    .await;

    // Helper: 32 ms (512 samples @ 16 kHz) frame with a single noise spike of 200 raw (>= 167)
    let make_spike_frame = |spike_val: i16| -> Vec<u8> {
        let mut frame = vec![0u8; 1024];
        let b = spike_val.to_le_bytes();
        frame[0] = b[0];
        frame[1] = b[1];
        frame
    };
    // Helper: 32 ms sustained speech frame (amplitude 1200 -> raw RMS 0.0366, boosted 3x = 0.11 >= 0.025)
    let make_speech_frame = || -> Vec<u8> {
        let mut frame = Vec::with_capacity(1024);
        for _ in 0..512 {
            frame.extend_from_slice(&1200i16.to_le_bytes());
        }
        frame
    };

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;

    // 1. Listening: periodic single-sample spikes (>= 167 raw) must NOT extend the 140ms watchdog
    fsm.begin_realtime_turn_for_test(&[]).await;
    assert_eq!(fsm.state(), FsmState::Listening);
    for _ in 0..6 {
        fsm.handle_audio_frame(&make_spike_frame(250)).await;
        tokio::time::sleep(Duration::from_millis(35)).await;
    }
    assert_eq!(
        fsm.state(),
        FsmState::Idle,
        "Single-sample noise spikes in Listening must not extend realtime watchdog"
    );

    // 2. FollowUp: single-sample spikes (>= 167 raw) must NOT cancel followup_task
    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 1500,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone("Хорошо, всё готово.".to_string()))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);

    // Feed noise spikes during FollowUp -> followup_task must still fire cleanly within ~180ms
    for _ in 0..4 {
        fsm.handle_audio_frame(&make_spike_frame(220)).await;
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    for _ in 0..30 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        fsm.state(),
        FsmState::Idle,
        "Noise spikes in FollowUp must NOT cancel followup_task"
    );

    // 3. FollowUp: sustained speech (>= 200ms) cancels followup_task AND arms bounded watchdog
    //    so dialog cannot hang until vad_max_utterance_sec (10s) if Codex Realtime ignores it!
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        follow_up_min_sec: 0.10,
        follow_up_base_sec: 0.10,
        follow_up_ask_bonus_sec: 0.0,
        follow_up_max_sec: 0.12,
        ..DialogueRuntimeSettings::default()
    })
    .await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_input_gain: 3.0,
        codex_realtime_fallback_local: false,
        vad_no_speech_timeout_sec: 0.25,
        vad_max_utterance_sec: 10.0,
        codex_realtime_idle_timeout_sec: 10.0,
        ..VoiceConfig::default()
    })
    .await;

    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 1500,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone("Обычный ответ.".to_string()))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);

    // Send 8 x 32ms = 256ms of sustained speech immediately
    let speech_frame = make_speech_frame();
    for _ in 0..8 {
        fsm.handle_audio_frame(&speech_frame).await;
    }

    // Past the 100ms FollowUp window, FSM must still be in FollowUp because followup_task was cancelled
    tokio::time::sleep(Duration::from_millis(140)).await;
    assert_eq!(
        fsm.state(),
        FsmState::FollowUp,
        "Sustained speech must cancel short FollowUp timeout"
    );

    // Past the 250ms bounded realtime watchdog (well before 10s vad_max_utterance_sec),
    // FSM must close cleanly to Idle via the armed watchdog!
    for _ in 0..30 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        fsm.state(),
        FsmState::Idle,
        "Bounded realtime watchdog armed on FollowUp speech must prevent 45s hang"
    );

    codex.stop().await;
}

#[test]
fn test_realtime_transcript_response_wait() {
    use engram_core::dialogue::fsm::realtime_transcript_response_wait;
    use std::time::{Duration, Instant};

    let start = Instant::now();
    let s = |secs: u64| start + Duration::from_secs(secs);
    let cap = Duration::from_secs(15);
    let stall = Duration::from_secs(8);
    let wait = |now, transcript, speech| {
        realtime_transcript_response_wait(now, start, transcript, speech, cap, stall)
    };

    // Transcript seen at +6s: keep waiting until +14s, then the response is overdue.
    assert_eq!(wait(s(10), Some(s(6)), None), Some(Duration::from_secs(4)));
    assert_eq!(wait(s(14), Some(s(6)), None), None);
    // Ongoing speech restarts the wait, so a user still talking is never cut off.
    assert_eq!(wait(s(14), Some(s(6)), Some(s(12))), Some(Duration::from_secs(6)));
    // VAD speech past the utterance cap (noise) no longer extends the wait...
    assert_eq!(wait(s(21), Some(s(6)), Some(s(20))), None);
    // ...but real transcript activity always does.
    assert_eq!(wait(s(21), Some(s(20)), Some(s(20))), Some(Duration::from_secs(7)));
    // Activity stamped before this watchdog started belongs to an earlier turn.
    let before = start.checked_sub(Duration::from_secs(1)).unwrap();
    assert_eq!(wait(s(9), Some(before), Some(before)), None);
    assert_eq!(wait(s(3), Some(before), None), Some(Duration::from_secs(5)));
}

#[tokio::test]
async fn test_realtime_abort_and_invalid_response_cancel_error_keep_session_alive() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::fsm::{
        classify_realtime_error, is_fatal_realtime_error, RealtimeErrorKind,
    };

    // 1. Error classification treats "Invalid value: 'response.cancel'" (any case) as Ignorable/non-fatal
    assert_eq!(
        classify_realtime_error("Invalid value: 'response.cancel'"),
        RealtimeErrorKind::Ignorable
    );
    assert!(!is_fatal_realtime_error("INVALID VALUE: 'RESPONSE.CANCEL'"));

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let station = SpyStation::new(Duration::from_millis(100));
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 10.0,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;

    // Abort via handle_stop(true) must return to Idle, suppress trailing audio, and keep session alive
    fsm.handle_stop(true).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(
        !ev_tx.is_closed(),
        "handle_stop(true) must keep Codex Realtime WebRTC session alive"
    );

    // Trailing audio chunk right after abort must be ignored under realtime_ignore_audio_until
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2000,
        })
        .unwrap();
    // Even if server ever emits "Invalid value: 'response.cancel'", event loop must treat it as non-fatal
    ev_tx
        .send(RealtimeEvent::Error(
            "Invalid value: 'response.cancel'".to_string(),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(
        station.announces.lock().await.is_empty(),
        "Trailing audio during suppression window after handle_stop(true) must be dropped"
    );
    assert!(
        !ev_tx.is_closed(),
        "Non-fatal Invalid value: 'response.cancel' must NOT tear down WebRTC session"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_followup_resume_returns_none_when_silence_timeout_expires_during_vad_reset() {
    use engram_core::config::DialogueRuntimeSettings;
    use engram_core::ml_client::{
        MlBackend, MlReadyzResponse, MlSttHealth, MlTtsHealth, MlVadHealth, SttResult, TtsAudio,
        VadDecision, VadResetOptions, VadState,
    };

    struct SlowFollowUpVadMl {
        slow_threshold: f32,
        delay: Duration,
    }

    #[async_trait]
    impl MlBackend for SlowFollowUpVadMl {
        async fn healthz(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn readyz(&self) -> anyhow::Result<MlReadyzResponse> {
            Ok(MlReadyzResponse {
                ready: true,
                status: "ok".into(),
                vad: MlVadHealth {
                    backend: "silero_onnx".into(),
                    ready: true,
                    detail: "ok".into(),
                },
                stt: MlSttHealth {
                    engine: "fake_stt".into(),
                    model: "v2".into(),
                    available: true,
                    detail: "ok".into(),
                },
                tts: MlTtsHealth {
                    engine: "fake_tts".into(),
                    speaker: "baya".into(),
                    sample_rate: 24000,
                    available: true,
                    detail: "ok".into(),
                },
            })
        }
        async fn vad_reset(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn vad_reset_with_options(
            &self,
            _session_id: &str,
            opts: VadResetOptions,
        ) -> anyhow::Result<()> {
            if opts.threshold == Some(self.slow_threshold) {
                tokio::time::sleep(self.delay).await;
            }
            Ok(())
        }
        async fn vad_frame(&self, _session_id: &str, _pcm16: &[u8]) -> anyhow::Result<VadDecision> {
            Ok(VadDecision {
                state: VadState::WaitingSpeech,
                speech_prob: 0.0,
                should_finalize: false,
                reason: "silence".into(),
            })
        }
        async fn stt_transcribe(&self, _pcm16: &[u8], _sample_rate: u32) -> anyhow::Result<SttResult> {
            Ok(SttResult {
                text: String::new(),
                latency_ms: 1.0,
                language: "ru".into(),
                engine: "fake_stt".into(),
            })
        }
        async fn tts_synthesize(&self, _text: &str) -> anyhow::Result<TtsAudio> {
            Ok(TtsAudio {
                pcm16: vec![0u8; 4800],
                sample_rate: 24000,
                latency_ms: 1.0,
                engine: "fake_tts".into(),
            })
        }
        fn tts_sample_rate(&self) -> u32 {
            24000
        }
    }

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = Arc::new(SlowFollowUpVadMl {
        slow_threshold: 0.59,
        delay: Duration::from_millis(220),
    });
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        ml as Arc<dyn MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        follow_up_min_sec: 0.10,
        follow_up_base_sec: 0.10,
        follow_up_ask_bonus_sec: 0.0,
        follow_up_max_sec: 0.12,
        follow_up_vad_threshold: 0.55,
        ..DialogueRuntimeSettings::default()
    })
    .await;

    fsm.handle_wake_or_start(true).await;
    fsm.handle_transcribed_text("Привет").await;
    transport
        .emit_delta("thr_1", "trn_1", "[[D:CONT]] Привет!")
        .await;
    transport.emit_completed("thr_1", "trn_1", None).await;
    for _ in 0..40 {
        if fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);

    // Switch follow_up_vad_threshold so the Automatic FollowUp resume's vad_reset_with_options
    // sleeps past the already-armed 100ms FollowUp timeout.
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        follow_up_min_sec: 0.10,
        follow_up_base_sec: 0.10,
        follow_up_ask_bonus_sec: 0.0,
        follow_up_max_sec: 0.12,
        follow_up_vad_threshold: 0.59,
        ..DialogueRuntimeSettings::default()
    })
    .await;

    let port = fsm.handle_wake_or_start(false).await;
    assert_eq!(
        port, None,
        "stale FollowUp resume after SilenceTimeout during vad_reset must return None"
    );
    assert_eq!(fsm.state(), FsmState::Idle);

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_tier2_retry_cancels_armed_watchdog_and_clears_audio_buffer() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    // Empty decisions -> FakeMl::vad_frame returns VadState::Speaking if ever probed on stale audio
    let ml = FakeMl::new(vec![], "ложный фолбэк");
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_input_gain: 3.0,
        codex_realtime_fallback_local: true,
        vad_no_speech_timeout_sec: 0.16,
        vad_max_utterance_sec: 10.0,
        codex_realtime_idle_timeout_sec: 10.0,
        ..VoiceConfig::default()
    })
    .await;
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        follow_up_min_sec: 3.0,
        follow_up_base_sec: 4.0,
        follow_up_ask_bonus_sec: 2.0,
        follow_up_max_sec: 6.0,
        ..DialogueRuntimeSettings::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;

    // Enter FollowUp with ~4.0s remaining (> 2.5s so Tier 2 retry stays in FollowUp)
    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 1500,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone("Обычный ответ.".to_string()))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);

    // Feed 8 x 32ms = 256ms sustained audio (>= 3200 bytes) -> cancels followup_task,
    // fills audio_buffer, and arms 160ms realtime_watchdog_task.
    let mut speech_frame = Vec::with_capacity(1024);
    for _ in 0..512 {
        speech_frame.extend_from_slice(&1200i16.to_le_bytes());
    }
    for _ in 0..8 {
        fsm.handle_audio_frame(&speech_frame).await;
    }

    // Filler transcript triggers Tier 2 retry -> MUST cancel old watchdog and clear audio_buffer
    ev_tx
        .send(RealtimeEvent::UserTranscriptDone("ммм".to_string()))
        .unwrap();

    // Wait well past the old 160ms watchdog timeout: FSM must remain in FollowUp with 0 STT calls
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        fsm.state(),
        FsmState::FollowUp,
        "Tier 2 retry must cancel old realtime_watchdog_task so FollowUp is not closed early"
    );
    assert_eq!(
        ml.stt_calls.load(Ordering::SeqCst),
        0,
        "Tier 2 retry must not allow stale watchdog to trigger STT fallback"
    );

    // Triggering handle_stop(false) with no new audio must NOT fall back on stale audio_buffer
    fsm.handle_stop(false).await;
    tokio::time::sleep(Duration::from_millis(260)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(
        ml.stt_calls.load(Ordering::SeqCst),
        0,
        "audio_buffer cleared on Tier 2 retry must prevent stale-audio STT fallback"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_tier3_closing_suppresses_trailing_audio_and_never_re_ducks() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::ClosingAckMode;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(vec![], "unused");
    let station = SpyStation::new(Duration::ZERO);
    let duck_events = Arc::new(tokio::sync::Mutex::new(Vec::<bool>::new()));
    let duck_events_cb = Arc::clone(&duck_events);

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        Some(Arc::new(move |active| {
            let log = Arc::clone(&duck_events_cb);
            Box::pin(async move {
                log.lock().await.push(active);
            })
        })),
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 15.0,
        ..VoiceConfig::default()
    })
    .await;
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        closing_ack_mode: ClosingAckMode::Silent,
        follow_up_min_sec: 3.0,
        follow_up_base_sec: 4.0,
        follow_up_max_sec: 6.0,
        ..DialogueRuntimeSettings::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;

    // Complete turn 1 so we are in FollowUp with ducking active
    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 1500,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone("Обычный ответ.".to_string()))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);

    let announces_before_close = station.announces.lock().await.len();
    duck_events.lock().await.clear();

    // Tier-3 closing ("спасибо, пока") closes dialogue and returns to Idle
    ev_tx
        .send(RealtimeEvent::UserTranscriptDone("спасибо, пока".to_string()))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(*duck_events.lock().await, vec![false]);

    // Trailing server AssistantAudioChunk arriving >300ms later (before AssistantTurnDone)
    // must be suppressed and NEVER trigger proactive_from_idle or re-duck
    tokio::time::sleep(Duration::from_millis(350)).await;
    ev_tx
        .send(RealtimeEvent::AssistantTranscriptDelta("Пожалуйста, обращайтесь!".to_string()))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![2u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2500,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(
        station.announces.lock().await.len(),
        announces_before_close,
        "trailing server audio after Tier-3 closing must not announce from idle"
    );
    assert_eq!(
        *duck_events.lock().await,
        vec![false],
        "trailing server audio after Tier-3 closing must not re-duck"
    );

    // Server AssistantTurnDone clears suppression cleanly without re-opening a turn
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone("Пожалуйста, обращайтесь!".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(*duck_events.lock().await, vec![false]);

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_closed_without_fallback_returns_idle_clears_ducking_and_sends_run_end() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(vec![], "unused");
    let station = SpyStation::new(Duration::from_secs(5));
    let publisher = SpyPublisher::new();
    let duck_events = Arc::new(tokio::sync::Mutex::new(Vec::<bool>::new()));
    let duck_events_cb = Arc::clone(&duck_events);

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        Some(Arc::new(move |active| {
            let log = Arc::clone(&duck_events_cb);
            Box::pin(async move {
                log.lock().await.push(active);
            })
        })),
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_fallback_local: true,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;

    // Start realtime turn via wake (sets ducked=true and media.ducking_active=true)
    // and begin speaking so realtime_response_started == true (!should_fallback)
    assert_eq!(fsm.handle_wake_or_start(true).await, Some(0));
    assert!(
        store.snapshot(None, None, false)["media"]["ducking_active"]
            .as_bool()
            .unwrap_or(false),
        "wake must set media.ducking_active = true"
    );
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2000,
        })
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::Speaking {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::Speaking);

    let run_ends_before = station.run_ends.load(Ordering::SeqCst);
    duck_events.lock().await.clear();

    // Server closes WebRTC session mid-response -> !should_fallback must still return_to_idle(),
    // clear ducking, abort announce/clip, and call send_run_end()
    ev_tx
        .send(RealtimeEvent::Closed(Some("server_closed_mid_turn".to_string())))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(
        *duck_events.lock().await,
        vec![false],
        "RealtimeEvent::Closed (!should_fallback) must invoke on_ducking(false)"
    );
    assert!(
        station.run_ends.load(Ordering::SeqCst) > run_ends_before,
        "RealtimeEvent::Closed (!should_fallback) must call station.send_run_end()"
    );
    assert!(
        !store.snapshot(None, None, false)["media"]["ducking_active"]
            .as_bool()
            .unwrap_or(true),
        "RealtimeEvent::Closed (!should_fallback) must clear media.ducking_active"
    );
    assert!(
        !publisher.aborted.lock().await.is_empty(),
        "RealtimeEvent::Closed (!should_fallback) must abort active streaming clip"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_tier3_closing_brief_ack_does_not_clobber_fresh_wake() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::ClosingAckMode;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(vec![], "unused");
    // 140ms announce delay so speak_one_shot("Пожалуйста!") is in flight when fresh wake arrives
    let station = SpyStation::new(Duration::from_millis(140));

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 15.0,
        ..VoiceConfig::default()
    })
    .await;
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        closing_ack_mode: ClosingAckMode::Brief,
        follow_up_min_sec: 3.0,
        follow_up_base_sec: 4.0,
        follow_up_max_sec: 6.0,
        ..DialogueRuntimeSettings::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;

    // Enter FollowUp after a completed turn
    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 1500,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone("Обычный ответ.".to_string()))
        .unwrap();
    for _ in 0..50 {
        if fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);

    let announces_before = station.announces.lock().await.len();
    // Soft closing ("спасибо") triggers Brief ack ("Пожалуйста!") via speak_one_shot
    ev_tx
        .send(RealtimeEvent::UserTranscriptDone("спасибо".to_string()))
        .unwrap();
    for _ in 0..40 {
        if station.announces.lock().await.len() > announces_before {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        station.announces.lock().await.len() > announces_before,
        "expected closing Brief ack announce to start"
    );

    // Fresh wake word arrives while Brief ack is still playing -> bumps turn_seq
    assert_eq!(fsm.handle_wake_or_start(true).await, Some(0));
    assert_eq!(fsm.state(), FsmState::Listening);

    // Wait past the Brief ack announce duration: close_epoch mismatch must keep new Listening turn alive
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        fsm.state(),
        FsmState::Listening,
        "stale Tier-3 closing after Brief ack must NOT reset fresh wake turn to Idle"
    );
    assert!(
        store.snapshot(None, None, false)["media"]["ducking_active"]
            .as_bool()
            .unwrap_or(false),
        "fresh wake turn must stay ducked"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_closed_does_not_abort_awaiting_approval_or_fresh_wake() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::codex::rpc_client::CodexApprovalRequest;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use tokio::sync::Notify;

    // Part A: RealtimeEvent::Closed (!should_fallback) during AwaitingApproval must NOT abort approval or force Idle
    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(vec![], "unused");
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig {
            approval_timeout_sec: 5.0,
            ..DialogueConfig::default()
        },
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;

    let fsm_appr = Arc::clone(&fsm);
    let appr_task = tokio::spawn(async move {
        fsm_appr
            .handle_approval_request(CodexApprovalRequest {
                request_id: json!(1),
                thread_id: "t-appr".to_string(),
                turn_id: Some("turn-appr".to_string()),
                command: "перезапустить сервис".to_string(),
                reason: String::new(),
                raw_params: json!({}),
            })
            .await
    });
    for _ in 0..40 {
        if fsm.state() == FsmState::AwaitingApproval {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::AwaitingApproval);

    // P2-R2-1: active_turn on the dashboard must survive RealtimeEvent::Closed during AwaitingApproval
    store.ensure_active_turn("approval-turn-1", "waiting_approval");
    let run_ends_before = station.run_ends.load(Ordering::SeqCst);
    ev_tx
        .send(RealtimeEvent::Closed(Some("idle_close_during_approval".to_string())))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        fsm.state(),
        FsmState::AwaitingApproval,
        "RealtimeEvent::Closed must NOT force Idle during AwaitingApproval"
    );
    assert_eq!(station.run_ends.load(Ordering::SeqCst), run_ends_before);
    assert_eq!(
        store.active_turn_snapshot().map(|t| t.turn_id),
        Some("approval-turn-1".to_string()),
        "RealtimeEvent::Closed with excluded==true must NOT wipe active_turn"
    );

    // Cleanly resolve approval via voice confirmation
    fsm.handle_transcribed_text("подтверждаю").await;
    let decision = appr_task.await.unwrap();
    assert!(decision.approved);

    // Part B: RealtimeEvent::Closed (!should_fallback) when a fresh wake bumps turn_seq mid-cleanup
    // must NOT kill the new turn back to Idle.
    struct HookedAbortPublisher {
        abort_started: Arc<Notify>,
        allow_continue: Arc<Notify>,
        seq: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl AudioClipPublisher for HookedAbortPublisher {
        fn create_stream_clip(&self, _sample_rate: u32) -> (String, String) {
            let n = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
            (format!("hook-stream-{n}"), format!("http://127.0.0.1/hook-{n}.wav"))
        }
        fn create_static_wav_clip(&self, _pcm16: &[u8], _sample_rate: u32) -> (String, String) {
            let n = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
            (format!("hook-static-{n}"), format!("http://127.0.0.1/hook-s-{n}.wav"))
        }
        async fn push_pcm_chunk(&self, _clip_id: &str, _pcm16: Vec<u8>) {}
        async fn finish_clip(&self, _clip_id: &str) {}
        async fn abort_clip(&self, _clip_id: &str) {
            self.abort_started.notify_one();
            self.allow_continue.notified().await;
        }
    }

    let abort_started = Arc::new(Notify::new());
    let allow_continue = Arc::new(Notify::new());
    let hooked_pub = Arc::new(HookedAbortPublisher {
        abort_started: Arc::clone(&abort_started),
        allow_continue: Arc::clone(&allow_continue),
        seq: AtomicUsize::new(0),
    });
    let store2 = StateStore::new(false);
    let station2 = SpyStation::new(Duration::from_secs(5));
    let fsm2 = DialogueFsm::new(
        DialogueConfig::default(),
        store2.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station2) as Arc<dyn StationBridge>,
        Arc::clone(&hooked_pub) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;
    fsm2.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx2, ev_rx2) = mpsc::unbounded_channel();
    fsm2.attach_realtime_event_stream_for_test(ev_rx2).await;
    assert_eq!(fsm2.handle_wake_or_start(true).await, Some(0));
    ev_tx2
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2000,
        })
        .unwrap();
    for _ in 0..40 {
        if fsm2.state() == FsmState::Speaking {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm2.state(), FsmState::Speaking);

    // Send Closed -> pauses inside abort_clip after capturing epoch and before shutdown/return_to_idle
    ev_tx2
        .send(RealtimeEvent::Closed(Some("server_reset".to_string())))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), abort_started.notified())
        .await
        .expect("expected Closed to enter abort_clip");

    // Fresh wake bumps turn_seq while Closed cleanup is in flight
    assert_eq!(fsm2.handle_wake_or_start(true).await, Some(0));
    assert_eq!(fsm2.state(), FsmState::Listening);

    // Let Closed finish shutdown_realtime_inner -> epoch mismatch MUST preserve new Listening turn
    allow_continue.notify_one();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        fsm2.state(),
        FsmState::Listening,
        "stale RealtimeEvent::Closed must NOT reset a fresh wake turn to Idle"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_closed_still_returns_idle_after_prior_completed_local_turn() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    // emit_approval=false runs a real local Codex + TTS turn to completion, leaving a finished
    // JoinHandle in g.tts_worker_task (since return_to_idle runs inside ann_task before tts_worker exits).
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(
        vec![VadDecision {
            state: VadState::SpeechEnded,
            speech_prob: 0.1,
            should_finalize: true,
            reason: "silence_end".into(),
        }],
        "привет",
    );
    let station = SpyStation::new(Duration::from_millis(200));
    let duck_events = Arc::new(tokio::sync::Mutex::new(Vec::<bool>::new()));
    let duck_events_cb = Arc::clone(&duck_events);

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        Some(Arc::new(move |active| {
            let log = Arc::clone(&duck_events_cb);
            Box::pin(async move {
                log.lock().await.push(active);
            })
        })),
        None,
        true,
    )
    .await;

    // 1. Complete one local pipeline turn (mode=Off so it returns directly to Idle)
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Local,
        ..VoiceConfig::default()
    })
    .await;
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        mode: DialogueMode::Off,
        ..DialogueRuntimeSettings::default()
    })
    .await;

    assert_eq!(fsm.handle_wake_or_start(true).await, Some(0));
    fsm.handle_audio_frame(&[0u8; 1024]).await;
    for _ in 0..40 {
        if fsm.active_turn_id().await.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    transport.emit_delta("thr_1", "trn_1", "Привет!").await;
    transport.emit_completed("thr_1", "trn_1", None).await;
    for _ in 0..80 {
        if fsm.state() == FsmState::Idle && station.run_ends.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::Idle);
    // Let tts_worker_task finish cleanly (leaving a finished JoinHandle in g.tts_worker_task)
    tokio::time::sleep(Duration::from_millis(30)).await;

    // 2. Switch to CodexRealtime (with Continuous mode so only Closed can transition Speaking -> Idle),
    //    start a realtime turn, enter Speaking, and emit RealtimeEvent::Closed.
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        ..VoiceConfig::default()
    })
    .await;
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        mode: DialogueMode::Continuous,
        ..DialogueRuntimeSettings::default()
    })
    .await;
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;

    assert_eq!(fsm.handle_wake_or_start(true).await, Some(0));
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2000,
        })
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::Speaking {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::Speaking);

    let run_ends_before = station.run_ends.load(Ordering::SeqCst);
    duck_events.lock().await.clear();

    // P1-R2-1: Finished tts_worker_task handle from the prior local turn must NOT disable Fix C
    ev_tx
        .send(RealtimeEvent::Closed(Some("closed_after_local_turn".to_string())))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        fsm.state(),
        FsmState::Idle,
        "finished local tts_worker_task must not prevent RealtimeEvent::Closed from returning to Idle"
    );
    assert_eq!(*duck_events.lock().await, vec![false]);
    assert!(station.run_ends.load(Ordering::SeqCst) > run_ends_before);
    assert!(
        !store.snapshot(None, None, false)["media"]["ducking_active"]
            .as_bool()
            .unwrap_or(true)
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_connected_watchdog_fallback_preserves_session_and_ignores_late_events() {
    use engram_core::codex::realtime_webrtc::{
        i16_to_pcm16_le_bytes, RealtimeEvent, WEBRTC_SAMPLE_RATE,
    };
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;
    use engram_core::ml_client::{VadDecision, VadState};
    use engram_core::state::ThinkingStepKind;

    let store = StateStore::new(false);
    // Manual Codex transport so we can hold the local fallback turn in Thinking while injecting late RealtimeEvents
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(
        vec![VadDecision {
            state: VadState::Speaking,
            speech_prob: 0.9,
            should_finalize: false,
            reason: String::new(),
        }],
        "продолжи воспроизведение через кодекс",
    );
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        mode: DialogueMode::Off,
        ..DialogueRuntimeSettings::default()
    })
    .await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        vad_no_speech_timeout_sec: 0.06,
        codex_realtime_idle_timeout_sec: 10.0,
        codex_realtime_fallback_local: true,
        codex_realtime_input_gain: 3.0,
        codex_realtime_agc_max_gain: 24.0,
        codex_realtime_noise_gate_peak: 55,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        store.snapshot(None, None, false)["voice"]["realtime_status"],
        "connected"
    );

    // Feed quiet Station 2 VQE speech (raw_peak = 141, 8 x 32ms = 256ms) -> RealtimeSpeechGate must accept it
    fsm.begin_realtime_turn_for_test(&[]).await;
    let quiet_speech_frame = i16_to_pcm16_le_bytes(
        &(0..512)
            .map(|i| ((i as f32 * 0.21).sin() * 141.0).round() as i16)
            .collect::<Vec<i16>>(),
    );
    for _ in 0..8 {
        fsm.handle_audio_frame(&quiet_speech_frame).await;
    }

    // Wait for watchdog fallback to launch local STT + Codex turn (stays in Thinking waiting for Codex deltas)
    for _ in 0..60 {
        if ml.stt_calls.load(Ordering::SeqCst) == 1 && fsm.active_turn_id().await.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fsm.state(), FsmState::Thinking);
    assert!(
        !ev_tx.is_closed() && fsm.is_realtime_active().await,
        "Watchdog fallback on connected WebRTC must NOT close the realtime session"
    );
    let snap_mid = store.snapshot(None, None, false);
    assert_eq!(
        snap_mid["voice"]["realtime_status"], "connected",
        "Connected watchdog fallback must NOT leave realtime_status stuck in 'fallback'"
    );
    assert!(snap_mid["voice"]["realtime_last_fallback_reason"].is_string());

    // Inject late RealtimeEvents from the aborted/timed-out realtime turn while local fallback is in Thinking
    ev_tx
        .send(RealtimeEvent::UserTranscriptDone(
            "запоздавший транскрипт".to_string(),
        ))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::StepStarted {
            step_id: "late-step".to_string(),
            kind: ThinkingStepKind::Tool,
            label: "Запоздавший шаг".to_string(),
            detail: None,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTranscriptDelta(
            "ЗАПОЗДАВШИЙ ОТВЕТ".to_string(),
        ))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2000,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "ЗАПОЗДАВШИЙ ОТВЕТ".to_string(),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Late RealtimeEvents must be ignored: still Thinking, no announce from late realtime audio
    assert_eq!(fsm.state(), FsmState::Thinking);
    assert!(
        station.announces.lock().await.is_empty(),
        "Late realtime audio during local fallback turn must be ignored"
    );

    // Now complete the local Codex turn -> local Silero TTS must deliver the real answer cleanly
    let tid = fsm.voice_thread_id().await.expect("voice_thread_id");
    let turn_id = fsm.active_turn_id().await.expect("active_turn_id");
    transport
        .emit_delta(&tid, &turn_id, "Готово, продолжаю.")
        .await;
    transport.emit_completed(&tid, &turn_id, None).await;

    for _ in 0..60 {
        if fsm.state() == FsmState::Idle && !station.announces.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(station.announces.lock().await.len(), 1);
    assert!(
        !ev_tx.is_closed() && fsm.is_realtime_active().await,
        "WebRTC session must remain warm and connected after local fallback turn finishes"
    );

    let snap_after = store.snapshot(None, None, false);
    assert_eq!(snap_after["voice"]["realtime_status"], "connected");
    let assistant_msgs: Vec<&str> = snap_after["dialogue"]["transcript"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["role"] == "assistant")
        .filter_map(|t| t["text"].as_str())
        .collect();
    assert_eq!(assistant_msgs, vec!["Готово, продолжаю."]);

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_transport_failure_fallback_schedules_reconnect_and_recovers() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(vec![], "погода после сбоя транспорта");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        mode: DialogueMode::Off,
        ..DialogueRuntimeSettings::default()
    })
    .await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        vad_no_speech_timeout_sec: 0.06,
        codex_realtime_idle_timeout_sec: 10.0,
        codex_realtime_fallback_local: true,
        ..VoiceConfig::default()
    })
    .await;

    // 1. Real connect/transport failure (!realtime_connected): watchdog falls back, shuts down broken
    //    session, sets realtime_status="fallback", AND schedules maybe_schedule_realtime_reconnect().
    let (_ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    let loud_pcm: Vec<u8> = [0x00u8, 0x10u8].repeat(1600);
    fsm.begin_realtime_turn_for_test(&loud_pcm).await;
    fsm.handle_stop(false).await;

    for _ in 0..40 {
        if ml.stt_calls.load(Ordering::SeqCst) == 1
            && !station.announces.lock().await.is_empty()
            && fsm.state() == FsmState::Idle
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 1);
    assert_eq!(station.announces.lock().await.len(), 1);
    assert_eq!(fsm.state(), FsmState::Idle);

    let snap_fb = store.snapshot(None, None, false);
    assert_eq!(snap_fb["voice"]["realtime_status"], "fallback");
    assert!(snap_fb["voice"]["realtime_last_fallback_reason"].is_string());
    assert!(
        fsm.is_realtime_reconnect_scheduled_for_test().await,
        "Transport/connect failure fallback must schedule automatic WebRTC reconnect"
    );
    assert_eq!(fsm.realtime_reconnect_attempts_for_test().await, 1);

    // 2. Wait past the 500 ms backoff and verify the scheduled reconnect actually attempts
    //    `thread/realtime/start` and transitions out of stuck "fallback" into "connecting".
    for _ in 0..50 {
        let sent_start = transport
            .sent
            .lock()
            .await
            .iter()
            .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("thread/realtime/start"));
        if sent_start {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        transport
            .sent
            .lock()
            .await
            .iter()
            .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("thread/realtime/start")),
        "Scheduled reconnect must initiate thread/realtime/start"
    );
    assert_eq!(
        store.snapshot(None, None, false)["voice"]["realtime_status"],
        "connecting"
    );

    // 3. When the recovered WebRTC session emits Connected, realtime_status returns to "connected"
    //    and reconnect attempts reset to 0.
    let (ev_tx2, ev_rx2) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx2).await;
    ev_tx2.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(
        store.snapshot(None, None, false)["voice"]["realtime_status"],
        "connected"
    );
    assert_eq!(fsm.realtime_reconnect_attempts_for_test().await, 0);

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_late_audio_after_fallback_return_to_idle_never_triggers_proactive_from_idle()
{
    use engram_core::codex::realtime_webrtc::{
        i16_to_pcm16_le_bytes, RealtimeEvent, WEBRTC_SAMPLE_RATE,
    };
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;
    use engram_core::ml_client::{VadDecision, VadState};

    let quiet_speech_frame = i16_to_pcm16_le_bytes(
        &(0..512)
            .map(|i| ((i as f32 * 0.21).sin() * 141.0).round() as i16)
            .collect::<Vec<i16>>(),
    );

    // Part A: OpenAI silent during local fallback while original 10s suppression window expires
    // during Thinking; after return_to_idle(), post-fallback suppression window is refreshed and
    // sliding chunks do NOT trigger proactive_from_idle or re-ducking.
    {
        let store = StateStore::new(false);
        let transport = InMemoryMockCodexTransport::new(false);
        let codex = CodexRpcClient::new(
            CodexConfig {
                mock_mode: false,
                ..CodexConfig::default()
            },
            Some(store.clone()),
            Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
        );
        codex.start().await.unwrap();

        let ml = FakeMl::new(
            vec![VadDecision {
                state: VadState::Speaking,
                speech_prob: 0.9,
                should_finalize: false,
                reason: String::new(),
            }],
            "какая погода",
        );
        let station = SpyStation::new(Duration::ZERO);
        let duck_events = Arc::new(Mutex::new(Vec::<bool>::new()));
        let duck_cb = Arc::clone(&duck_events);
        let fsm = DialogueFsm::new(
            DialogueConfig::default(),
            store.clone(),
            Arc::clone(&ml) as Arc<dyn MlBackend>,
            Arc::clone(&codex),
            Arc::clone(&station) as Arc<dyn StationBridge>,
            SpyPublisher::new(),
            None,
            Some(Arc::new(move |active| {
                let log = Arc::clone(&duck_cb);
                Box::pin(async move {
                    log.lock().await.push(active);
                })
            })),
            None,
            true,
        )
        .await;

        fsm.set_dialogue_settings(DialogueRuntimeSettings {
            mode: DialogueMode::Off,
            ..DialogueRuntimeSettings::default()
        })
        .await;
        fsm.configure_voice(VoiceConfig {
            pipeline_mode: VoicePipelineMode::CodexRealtime,
            vad_no_speech_timeout_sec: 0.06,
            codex_realtime_idle_timeout_sec: 15.0,
            codex_realtime_fallback_local: true,
            ..VoiceConfig::default()
        })
        .await;

        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        fsm.attach_realtime_event_stream_for_test(ev_rx).await;
        ev_tx.send(RealtimeEvent::Connected).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        fsm.begin_realtime_turn_for_test(&[]).await;
        for _ in 0..8 {
            fsm.handle_audio_frame(&quiet_speech_frame).await;
        }
        for _ in 0..60 {
            if fsm.active_turn_id().await.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(fsm.state(), FsmState::Thinking);

        // Simulate local fallback taking > 10s so the original watchdog suppression window expired
        fsm.expire_realtime_audio_suppression_for_test().await;

        let tid = fsm.voice_thread_id().await.expect("voice_thread_id");
        let turn_id = fsm.active_turn_id().await.expect("active_turn_id");
        transport.emit_delta(&tid, &turn_id, "Сегодня солнечно.").await;
        transport.emit_completed(&tid, &turn_id, None).await;

        for _ in 0..60 {
            if fsm.state() == FsmState::Idle && !station.announces.lock().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(fsm.state(), FsmState::Idle);
        let announces_after_local = station.announces.lock().await.len();
        assert_eq!(announces_after_local, 1);
        duck_events.lock().await.clear();

        // Late OpenAI audio arrives after return_to_idle() -> must NOT hit proactive_from_idle or re-duck
        ev_tx
            .send(RealtimeEvent::AssistantAudioChunk {
                pcm16_48k: vec![2u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
                peak: 2200,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(fsm.state(), FsmState::Idle);
        assert_eq!(
            station.announces.lock().await.len(),
            announces_after_local,
            "late AssistantAudioChunk after local fallback return_to_idle must not trigger proactive_from_idle"
        );
        assert!(
            duck_events.lock().await.is_empty(),
            "late AssistantAudioChunk after return_to_idle must not re-duck"
        );
        codex.stop().await;
    }

    // Part B: OpenAI starts streaming late audio DURING local fallback without AssistantTurnDone
    // (realtime_stale_response_in_flight == true). On return_to_idle(), FSM recycles the polluted
    // WebRTC session so trailing chunks cannot leak into Idle even after suppression expires.
    {
        let store = StateStore::new(false);
        let transport = InMemoryMockCodexTransport::new(false);
        let codex = CodexRpcClient::new(
            CodexConfig {
                mock_mode: false,
                ..CodexConfig::default()
            },
            Some(store.clone()),
            Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
        );
        codex.start().await.unwrap();

        let ml = FakeMl::new(
            vec![VadDecision {
                state: VadState::Speaking,
                speech_prob: 0.9,
                should_finalize: false,
                reason: String::new(),
            }],
            "какая погода",
        );
        let station = SpyStation::new(Duration::ZERO);
        let duck_events = Arc::new(Mutex::new(Vec::<bool>::new()));
        let duck_cb = Arc::clone(&duck_events);
        let fsm = DialogueFsm::new(
            DialogueConfig::default(),
            store.clone(),
            Arc::clone(&ml) as Arc<dyn MlBackend>,
            Arc::clone(&codex),
            Arc::clone(&station) as Arc<dyn StationBridge>,
            SpyPublisher::new(),
            None,
            Some(Arc::new(move |active| {
                let log = Arc::clone(&duck_cb);
                Box::pin(async move {
                    log.lock().await.push(active);
                })
            })),
            None,
            true,
        )
        .await;

        fsm.set_dialogue_settings(DialogueRuntimeSettings {
            mode: DialogueMode::Off,
            ..DialogueRuntimeSettings::default()
        })
        .await;
        fsm.configure_voice(VoiceConfig {
            pipeline_mode: VoicePipelineMode::CodexRealtime,
            vad_no_speech_timeout_sec: 0.06,
            codex_realtime_idle_timeout_sec: 15.0,
            codex_realtime_fallback_local: true,
            ..VoiceConfig::default()
        })
        .await;

        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        fsm.attach_realtime_event_stream_for_test(ev_rx).await;
        ev_tx.send(RealtimeEvent::Connected).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        fsm.begin_realtime_turn_for_test(&[]).await;
        for _ in 0..8 {
            fsm.handle_audio_frame(&quiet_speech_frame).await;
        }
        for _ in 0..60 {
            if fsm.active_turn_id().await.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(fsm.state(), FsmState::Thinking);

        // OpenAI starts streaming late audio during local fallback (no AssistantTurnDone yet)
        ev_tx
            .send(RealtimeEvent::AssistantAudioChunk {
                pcm16_48k: vec![3u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
                peak: 2400,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        let tid = fsm.voice_thread_id().await.expect("voice_thread_id");
        let turn_id = fsm.active_turn_id().await.expect("active_turn_id");
        transport.emit_delta(&tid, &turn_id, "Сегодня облачно.").await;
        transport.emit_completed(&tid, &turn_id, None).await;

        for _ in 0..60 {
            if fsm.state() == FsmState::Idle && !station.announces.lock().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(fsm.state(), FsmState::Idle);
        assert!(
            ev_tx.is_closed(),
            "polluted WebRTC session with stale OpenAI response in flight must be recycled on return_to_idle"
        );
        assert!(
            fsm.is_realtime_reconnect_scheduled_for_test().await,
            "recycled polluted session must schedule clean WebRTC reconnect"
        );
        assert_eq!(station.announces.lock().await.len(), 1);
        codex.stop().await;
    }
}

#[tokio::test]
async fn test_realtime_late_audio_after_fallback_to_followup_resume_is_suppressed() {
    use engram_core::codex::realtime_webrtc::{
        i16_to_pcm16_le_bytes, RealtimeEvent, WEBRTC_SAMPLE_RATE,
    };
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;
    use engram_core::ml_client::{VadDecision, VadState};

    let quiet_speech_frame = i16_to_pcm16_le_bytes(
        &(0..512)
            .map(|i| ((i as f32 * 0.21).sin() * 141.0).round() as i16)
            .collect::<Vec<i16>>(),
    );

    // Part A: OpenAI silent during local fallback -> exits to FollowUp keeping WebRTC alive ->
    // Pulsar calls handle_wake_or_start(false) -> late AssistantAudioChunk MUST NOT play over FollowUp.
    {
        let store = StateStore::new(false);
        let transport = InMemoryMockCodexTransport::new(false);
        let codex = CodexRpcClient::new(
            CodexConfig {
                mock_mode: false,
                ..CodexConfig::default()
            },
            Some(store.clone()),
            Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
        );
        codex.start().await.unwrap();

        let ml = FakeMl::new(
            vec![VadDecision {
                state: VadState::Speaking,
                speech_prob: 0.9,
                should_finalize: false,
                reason: String::new(),
            }],
            "расскажи новости",
        );
        let station = SpyStation::new(Duration::ZERO);
        let fsm = DialogueFsm::new(
            DialogueConfig::default(),
            store.clone(),
            Arc::clone(&ml) as Arc<dyn MlBackend>,
            Arc::clone(&codex),
            Arc::clone(&station) as Arc<dyn StationBridge>,
            SpyPublisher::new(),
            None,
            None,
            None,
            true,
        )
        .await;

        fsm.set_dialogue_settings(DialogueRuntimeSettings {
            mode: DialogueMode::Continuous,
            follow_up_min_sec: 3.0,
            follow_up_base_sec: 4.0,
            follow_up_max_sec: 6.0,
            ..DialogueRuntimeSettings::default()
        })
        .await;
        fsm.configure_voice(VoiceConfig {
            pipeline_mode: VoicePipelineMode::CodexRealtime,
            vad_no_speech_timeout_sec: 0.06,
            codex_realtime_idle_timeout_sec: 15.0,
            codex_realtime_fallback_local: true,
            ..VoiceConfig::default()
        })
        .await;

        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        fsm.attach_realtime_event_stream_for_test(ev_rx).await;
        ev_tx.send(RealtimeEvent::Connected).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        fsm.begin_realtime_turn_for_test(&[]).await;
        for _ in 0..8 {
            fsm.handle_audio_frame(&quiet_speech_frame).await;
        }
        for _ in 0..60 {
            if fsm.active_turn_id().await.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(fsm.state(), FsmState::Thinking);

        let tid = fsm.voice_thread_id().await.expect("voice_thread_id");
        let turn_id = fsm.active_turn_id().await.expect("active_turn_id");
        transport
            .emit_delta(&tid, &turn_id, "[[D:CONT]] Новости готовы.")
            .await;
        transport.emit_completed(&tid, &turn_id, None).await;

        for _ in 0..60 {
            if fsm.state() == FsmState::FollowUp {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(fsm.state(), FsmState::FollowUp);
        assert!(
            !ev_tx.is_closed() && fsm.is_realtime_active().await,
            "session must stay alive when OpenAI remained silent during local fallback"
        );

        // Pulsar opens FollowUp mic -> handle_wake_or_start(false) must NOT drop active suppression
        assert_eq!(fsm.handle_wake_or_start(false).await, Some(0));
        assert_eq!(fsm.state(), FsmState::FollowUp);
        let announces_before_late = station.announces.lock().await.len();

        // Late OpenAI AssistantAudioChunk arrives right after followup_resume -> must be suppressed
        ev_tx
            .send(RealtimeEvent::AssistantAudioChunk {
                pcm16_48k: vec![4u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
                peak: 2300,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            fsm.state(),
            FsmState::FollowUp,
            "late AssistantAudioChunk after followup_resume must not transition FollowUp to Speaking"
        );
        assert_eq!(
            station.announces.lock().await.len(),
            announces_before_late,
            "late AssistantAudioChunk after followup_resume must not announce"
        );
        codex.stop().await;
    }

    // Part B: OpenAI started sending late audio DURING local fallback (no AssistantTurnDone) ->
    // transitioning into FollowUp recycles the polluted session before FollowUp + followup_resume.
    {
        let store = StateStore::new(false);
        let transport = InMemoryMockCodexTransport::new(false);
        let codex = CodexRpcClient::new(
            CodexConfig {
                mock_mode: false,
                ..CodexConfig::default()
            },
            Some(store.clone()),
            Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
        );
        codex.start().await.unwrap();

        let ml = FakeMl::new(
            vec![VadDecision {
                state: VadState::Speaking,
                speech_prob: 0.9,
                should_finalize: false,
                reason: String::new(),
            }],
            "расскажи новости",
        );
        let station = SpyStation::new(Duration::ZERO);
        let fsm = DialogueFsm::new(
            DialogueConfig::default(),
            store.clone(),
            Arc::clone(&ml) as Arc<dyn MlBackend>,
            Arc::clone(&codex),
            Arc::clone(&station) as Arc<dyn StationBridge>,
            SpyPublisher::new(),
            None,
            None,
            None,
            true,
        )
        .await;

        fsm.set_dialogue_settings(DialogueRuntimeSettings {
            mode: DialogueMode::Continuous,
            follow_up_min_sec: 3.0,
            follow_up_base_sec: 4.0,
            follow_up_max_sec: 6.0,
            ..DialogueRuntimeSettings::default()
        })
        .await;
        fsm.configure_voice(VoiceConfig {
            pipeline_mode: VoicePipelineMode::CodexRealtime,
            vad_no_speech_timeout_sec: 0.06,
            codex_realtime_idle_timeout_sec: 15.0,
            codex_realtime_fallback_local: true,
            ..VoiceConfig::default()
        })
        .await;

        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        fsm.attach_realtime_event_stream_for_test(ev_rx).await;
        ev_tx.send(RealtimeEvent::Connected).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        fsm.begin_realtime_turn_for_test(&[]).await;
        for _ in 0..8 {
            fsm.handle_audio_frame(&quiet_speech_frame).await;
        }
        for _ in 0..60 {
            if fsm.active_turn_id().await.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(fsm.state(), FsmState::Thinking);

        // OpenAI starts streaming late response during local fallback
        ev_tx
            .send(RealtimeEvent::AssistantAudioChunk {
                pcm16_48k: vec![5u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
                peak: 2500,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;

        let tid = fsm.voice_thread_id().await.expect("voice_thread_id");
        let turn_id = fsm.active_turn_id().await.expect("active_turn_id");
        transport
            .emit_delta(&tid, &turn_id, "[[D:CONT]] Вот сводка.")
            .await;
        transport.emit_completed(&tid, &turn_id, None).await;

        for _ in 0..60 {
            if fsm.state() == FsmState::FollowUp {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(fsm.state(), FsmState::FollowUp);
        assert!(
            ev_tx.is_closed(),
            "polluted WebRTC session must be recycled before entering FollowUp"
        );
        assert_eq!(fsm.handle_wake_or_start(false).await, Some(0));
        assert_eq!(fsm.state(), FsmState::FollowUp);
        codex.stop().await;
    }
}

#[tokio::test]
async fn test_realtime_clear_pending_audio_called_on_all_turn_boundaries() {
    use engram_core::codex::realtime_webrtc::{
        i16_to_pcm16_le_bytes, RealtimeEvent, RealtimeWebRtcSession, WEBRTC_SAMPLE_RATE,
    };
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::{ClosingAckMode, DialogueMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(vec![], "");
    let station = SpyStation::new(Duration::from_millis(40));
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 15.0,
        ..VoiceConfig::default()
    })
    .await;
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        mode: DialogueMode::Continuous,
        closing_ack_mode: ClosingAckMode::Silent,
        follow_up_min_sec: 3.0,
        follow_up_base_sec: 4.0,
        follow_up_max_sec: 6.0,
        ..DialogueRuntimeSettings::default()
    })
    .await;

    let (stub_session, ev_tx, pending_samples, clear_calls) =
        RealtimeWebRtcSession::new_stub_for_test(Arc::clone(&codex));
    let stub_session = Arc::new(stub_session);
    fsm.attach_realtime_session_for_test(Arc::clone(&stub_session))
        .await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    let pcm_chunk = i16_to_pcm16_le_bytes(&vec![400i16; 320]);

    // 1. Warm wake reuse clears stale pending audio
    stub_session.send_pcm16_16k(pcm_chunk.clone()).unwrap();
    stub_session.send_pcm16_16k(pcm_chunk.clone()).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(pending_samples.load(Ordering::SeqCst) > 0);
    let clears_before = clear_calls.load(Ordering::SeqCst);
    assert_eq!(fsm.handle_wake_or_start(true).await, Some(0));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(pending_samples.load(Ordering::SeqCst), 0);
    assert!(clear_calls.load(Ordering::SeqCst) > clears_before);

    // 2. AudioAction::StartStream clears pending audio when assistant starts speaking
    fsm.handle_audio_frame(&pcm_chunk).await;
    fsm.handle_audio_frame(&pcm_chunk).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(pending_samples.load(Ordering::SeqCst) > 0);
    let clears_before = clear_calls.load(Ordering::SeqCst);
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2000,
        })
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::Speaking {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::Speaking);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(pending_samples.load(Ordering::SeqCst), 0);
    assert!(clear_calls.load(Ordering::SeqCst) > clears_before);

    // 3. Complete turn -> FollowUp -> followup_resume clears pending audio
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone("Ответ.".to_string()))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);
    stub_session.send_pcm16_16k(pcm_chunk.clone()).unwrap();
    stub_session.send_pcm16_16k(pcm_chunk.clone()).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(pending_samples.load(Ordering::SeqCst) > 0);
    let clears_before = clear_calls.load(Ordering::SeqCst);
    assert_eq!(fsm.handle_wake_or_start(false).await, Some(0));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(pending_samples.load(Ordering::SeqCst), 0);
    assert!(clear_calls.load(Ordering::SeqCst) > clears_before);

    // 4. handle_stop(true) abort clears pending audio
    fsm.handle_audio_frame(&pcm_chunk).await;
    fsm.handle_audio_frame(&pcm_chunk).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(pending_samples.load(Ordering::SeqCst) > 0);
    let clears_before = clear_calls.load(Ordering::SeqCst);
    fsm.handle_stop(true).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(pending_samples.load(Ordering::SeqCst), 0);
    assert!(clear_calls.load(Ordering::SeqCst) > clears_before);

    // 5. Local media command interception clears pending audio
    // Note: step 4's abort after audio intentionally hard-resets the session to block orphan replies;
    // re-attach a fresh stub session for step 5.
    let (stub_session2, ev_tx2, pending_samples2, clear_calls2) =
        RealtimeWebRtcSession::new_stub_for_test(Arc::clone(&codex));
    let stub_session2 = Arc::new(stub_session2);
    fsm.attach_realtime_session_for_test(Arc::clone(&stub_session2))
        .await;
    ev_tx2.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    assert_eq!(fsm.handle_wake_or_start(true).await, Some(0));
    fsm.handle_audio_frame(&pcm_chunk).await;
    fsm.handle_audio_frame(&pcm_chunk).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(pending_samples2.load(Ordering::SeqCst) > 0);
    let clears_before = clear_calls2.load(Ordering::SeqCst);
    ev_tx2
        .send(RealtimeEvent::UserTranscriptDone("пауза".to_string()))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(pending_samples2.load(Ordering::SeqCst), 0);
    assert!(clear_calls2.load(Ordering::SeqCst) > clears_before);

    // 6. Tier 3 closing clears pending audio
    // Local command interception intentionally stops the session to prevent MCP double-execution;
    // re-attach a fresh stub session for step 6.
    let (stub_session3, ev_tx3, pending_samples3, clear_calls3) =
        RealtimeWebRtcSession::new_stub_for_test(Arc::clone(&codex));
    let stub_session3 = Arc::new(stub_session3);
    fsm.attach_realtime_session_for_test(Arc::clone(&stub_session3))
        .await;
    ev_tx3.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    assert_eq!(fsm.handle_wake_or_start(true).await, Some(0));
    fsm.handle_audio_frame(&pcm_chunk).await;
    fsm.handle_audio_frame(&pcm_chunk).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(pending_samples3.load(Ordering::SeqCst) > 0);
    let clears_before = clear_calls3.load(Ordering::SeqCst);
    ev_tx3
        .send(RealtimeEvent::UserTranscriptDone("спасибо, пока".to_string()))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(pending_samples3.load(Ordering::SeqCst), 0);
    assert!(clear_calls3.load(Ordering::SeqCst) > clears_before);

    fsm.shutdown_realtime(None).await;
    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_tier2_retry_from_local_fallback_restores_realtime_turn_active() {
    use engram_core::codex::realtime_webrtc::{
        i16_to_pcm16_le_bytes, RealtimeEvent, WEBRTC_SAMPLE_RATE,
    };
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;
    use engram_core::ml_client::{VadDecision, VadState};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    // STT returns filler "ммм" so Tier 2 noise rejection retry triggers in FollowUp
    let ml = FakeMl::new(
        vec![VadDecision {
            state: VadState::Speaking,
            speech_prob: 0.9,
            should_finalize: false,
            reason: String::new(),
        }],
        "ммм",
    );
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        mode: DialogueMode::Continuous,
        follow_up_min_sec: 4.0,
        follow_up_base_sec: 5.0,
        follow_up_max_sec: 7.0,
        ..DialogueRuntimeSettings::default()
    })
    .await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        vad_no_speech_timeout_sec: 0.06,
        codex_realtime_idle_timeout_sec: 15.0,
        codex_realtime_fallback_local: true,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Enter FollowUp with ~5.0s window (> 2.5s) via normal realtime turn
    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![1u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 1500,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone("Обычный ответ.".to_string()))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);

    // Feed audio in FollowUp -> triggers watchdog fallback -> STT returns "ммм" -> Tier 2 retry
    let quiet_speech_frame = i16_to_pcm16_le_bytes(
        &(0..512)
            .map(|i| ((i as f32 * 0.21).sin() * 141.0).round() as i16)
            .collect::<Vec<i16>>(),
    );
    // Count only non-probe vad_reset_with_options calls
    let vad_opts_before = ml.vad_reset_opts.lock().await.len();
    for _ in 0..8 {
        fsm.handle_audio_frame(&quiet_speech_frame).await;
    }
    for _ in 0..60 {
        if ml.stt_calls.load(Ordering::SeqCst) == 1 && fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fsm.state(), FsmState::FollowUp);
    assert!(
        fsm.is_realtime_turn_active_for_test().await,
        "Tier 2 retry in FollowUp with alive realtime session must restore realtime_turn_active=true"
    );
    assert_eq!(
        ml.vad_reset_opts.lock().await.len(),
        vad_opts_before,
        "Tier 2 retry with alive realtime session must skip ml.vad_reset_with_options"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_tts_error_during_local_fallback_schedules_idle_teardown() {
    use engram_core::codex::realtime_webrtc::{i16_to_pcm16_le_bytes, RealtimeEvent};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;
    use engram_core::ml_client::{VadDecision, VadResetOptions, VadState};

    struct FailingTtsMl {
        stt_calls: AtomicUsize,
    }
    #[async_trait]
    impl MlBackend for FailingTtsMl {
        async fn healthz(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn readyz(&self) -> anyhow::Result<MlReadyzResponse> {
            Ok(MlReadyzResponse {
                ready: true,
                status: "ok".into(),
                vad: MlVadHealth {
                    backend: "silero_onnx".into(),
                    ready: true,
                    detail: "ok".into(),
                },
                stt: MlSttHealth {
                    engine: "fake_stt".into(),
                    model: "v2".into(),
                    available: true,
                    detail: "ok".into(),
                },
                tts: MlTtsHealth {
                    engine: "fake_tts".into(),
                    speaker: "baya".into(),
                    sample_rate: 24000,
                    available: true,
                    detail: "ok".into(),
                },
            })
        }
        async fn vad_reset(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn vad_reset_with_options(
            &self,
            _session_id: &str,
            _opts: VadResetOptions,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn vad_frame(&self, _session_id: &str, _pcm16: &[u8]) -> anyhow::Result<VadDecision> {
            Ok(VadDecision {
                state: VadState::Speaking,
                speech_prob: 0.9,
                should_finalize: false,
                reason: String::new(),
            })
        }
        async fn stt_transcribe(&self, _pcm16: &[u8], _sr: u32) -> anyhow::Result<SttResult> {
            self.stt_calls.fetch_add(1, Ordering::SeqCst);
            Ok(SttResult {
                text: "сколько времени".to_string(),
                latency_ms: 1.0,
                language: "ru".into(),
                engine: "fake_stt".into(),
            })
        }
        async fn tts_synthesize(&self, _text: &str) -> anyhow::Result<TtsAudio> {
            Err(anyhow::anyhow!("simulated TTS worker failure"))
        }
        fn tts_sample_rate(&self) -> u32 {
            24000
        }
    }

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(true);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = Arc::new(FailingTtsMl {
        stt_calls: AtomicUsize::new(0),
    });
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        mode: DialogueMode::Off,
        ..DialogueRuntimeSettings::default()
    })
    .await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        vad_no_speech_timeout_sec: 0.06,
        codex_realtime_idle_timeout_sec: 15.0,
        codex_realtime_fallback_local: true,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    fsm.begin_realtime_turn_for_test(&[]).await;
    let quiet_speech_frame = i16_to_pcm16_le_bytes(
        &(0..512)
            .map(|i| ((i as f32 * 0.21).sin() * 141.0).round() as i16)
            .collect::<Vec<i16>>(),
    );
    for _ in 0..8 {
        fsm.handle_audio_frame(&quiet_speech_frame).await;
    }

    // Watchdog falls back -> local Codex replies -> TTS fails -> recover_pipeline_error returns to Idle
    // AND schedules realtime idle teardown so the warm WebRTC session doesn't leak without a timer.
    for _ in 0..60 {
        if ml.stt_calls.load(Ordering::SeqCst) == 1 && fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(fsm.is_realtime_active().await);
    assert!(
        fsm.is_realtime_idle_teardown_scheduled_for_test().await,
        "recover_pipeline_error after TTS error must schedule realtime_idle_task"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_transport_failure_defers_reconnect_until_local_fallback_finishes() {
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    // Manual Codex transport so we hold the local fallback Codex turn in Thinking past the 500ms backoff
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(vec![], "долгий локальный запрос");
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        mode: DialogueMode::Off,
        ..DialogueRuntimeSettings::default()
    })
    .await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        vad_no_speech_timeout_sec: 0.06,
        codex_realtime_idle_timeout_sec: 10.0,
        codex_realtime_fallback_local: true,
        ..VoiceConfig::default()
    })
    .await;

    // Transport failure (!realtime_connected): watchdog falls back to local STT+Codex
    let (_ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    let loud_pcm: Vec<u8> = [0x00u8, 0x10u8].repeat(1600);
    fsm.begin_realtime_turn_for_test(&loud_pcm).await;
    fsm.handle_stop(false).await;

    for _ in 0..60 {
        if fsm.active_turn_id().await.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(fsm.state(), FsmState::Thinking);

    // Wait 650ms (past the 500ms first backoff): while local turn/start is still active,
    // background reconnect MUST stay deferred without burning attempts or sending thread/realtime/start.
    tokio::time::sleep(Duration::from_millis(650)).await;
    assert!(
        !fsm.is_realtime_reconnect_scheduled_for_test().await,
        "reconnect must stay deferred while local fallback turn is still in flight"
    );
    assert_eq!(
        fsm.realtime_reconnect_attempts_for_test().await,
        0,
        "deferred reconnect must not burn attempts during active local fallback turn"
    );
    let sent_start_during_local = transport
        .sent
        .lock()
        .await
        .iter()
        .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("thread/realtime/start"));
    assert!(
        !sent_start_during_local,
        "thread/realtime/start must not compete with active local turn/start"
    );

    // Complete local fallback turn -> reconnect is now scheduled and executes cleanly
    let tid = fsm.voice_thread_id().await.expect("voice_thread_id");
    let turn_id = fsm.active_turn_id().await.expect("active_turn_id");
    transport.emit_delta(&tid, &turn_id, "Готово.").await;
    transport.emit_completed(&tid, &turn_id, None).await;

    for _ in 0..60 {
        if fsm.state() == FsmState::Idle && !station.announces.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(
        fsm.is_realtime_reconnect_scheduled_for_test().await,
        "deferred reconnect must be scheduled immediately once local fallback completes"
    );
    assert_eq!(fsm.realtime_reconnect_attempts_for_test().await, 1);

    for _ in 0..50 {
        let sent_start = transport
            .sent
            .lock()
            .await
            .iter()
            .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("thread/realtime/start"));
        if sent_start {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        transport
            .sent
            .lock()
            .await
            .iter()
            .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("thread/realtime/start")),
        "deferred reconnect must initiate thread/realtime/start after local fallback finishes"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_abort_after_audio_stops_session_and_blocks_orphan_reply() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(vec![], "тише");
    let station = SpyStation::new(Duration::ZERO);
    let duck_events = Arc::new(Mutex::new(Vec::<bool>::new()));
    let duck_events_cb = Arc::clone(&duck_events);

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        Some(Arc::new(move |active| {
            let log = Arc::clone(&duck_events_cb);
            Box::pin(async move {
                log.lock().await.push(active);
            })
        })),
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_fallback_local: true,
        codex_realtime_idle_timeout_sec: 15.0,
        ..VoiceConfig::default()
    })
    .await;

    // Ensure voice_thread_id is initialized so shutdown sends thread/realtime/stop
    let tid = fsm.ensure_voice_thread().await.unwrap();
    assert_eq!(tid, "thr_1");

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    // 1. VoiceStart + PCM audio frames (simulating "Алиса, тише" streamed before Pulsar aborts)
    assert_eq!(fsm.handle_wake_or_start(true).await, Some(0));
    assert_eq!(fsm.state(), FsmState::Listening);
    let pcm_frame: Vec<u8> = vec![0x40, 0x10].repeat(320); // 20ms @ 16kHz
    fsm.handle_audio_frame(&pcm_frame).await;
    fsm.handle_audio_frame(&pcm_frame).await;

    // Also simulate delegation already started before abort=true so we verify turn/interrupt
    ev_tx
        .send(RealtimeEvent::DelegationStarted {
            step_id: "del-test".to_string(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    let run_ends_before = station.run_ends.load(Ordering::SeqCst);
    transport.sent.lock().await.clear();

    // 2. Pulsar local command spotter fires abort=true
    fsm.handle_stop(true).await;

    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(
        ev_tx.is_closed(),
        "handle_stop(abort=true) after audio frames must close the active realtime session"
    );
    assert_eq!(
        ml.stt_calls.load(Ordering::SeqCst),
        0,
        "intentional abort must NOT trigger fallback_realtime_to_local"
    );
    assert!(
        station.run_ends.load(Ordering::SeqCst) > run_ends_before,
        "handle_stop(abort=true) must send VoiceAssistantRunEnd"
    );
    assert!(
        !store.snapshot(None, None, false)["media"]["ducking_active"]
            .as_bool()
            .unwrap_or(true),
        "handle_stop(abort=true) must release ducking cleanly"
    );

    let snap = store.snapshot(None, None, false);
    assert_eq!(
        snap["voice"]["realtime_status"], "inactive",
        "intentional shutdown on abort must stay inactive, never fallback"
    );
    assert!(snap["voice"]["realtime_last_fallback_reason"].is_null());

    {
        let sent = transport.sent.lock().await;
        let has_rt_stop = sent
            .iter()
            .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("thread/realtime/stop"));
        let has_interrupt = sent
            .iter()
            .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("turn/interrupt"));
        assert!(
            has_rt_stop,
            "handle_stop(abort=true) after audio must send thread/realtime/stop, got: {:?}",
            *sent
        );
        assert!(
            has_interrupt,
            "handle_stop(abort=true) while delegation in flight must send turn/interrupt"
        );
    }

    // 3. Wait for background reconnect task (~500ms backoff) to attempt thread/realtime/start
    let mut reconnect_started = false;
    for _ in 0..40 {
        if transport
            .sent
            .lock()
            .await
            .iter()
            .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("thread/realtime/start"))
        {
            reconnect_started = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        reconnect_started,
        "handle_stop(abort=true) must schedule background realtime reconnect"
    );

    // 4. Even if a fresh realtime stream is attached in IDLE, a late orphan AssistantAudioChunk
    //    without a new delegation must be ignored (no announce, no Speaking, no FollowUp).
    fsm.shutdown_realtime(None).await;
    let (ev_tx2, ev_rx2) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx2).await;
    ev_tx2.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;

    let announces_before = station.announces.lock().await.len();
    ev_tx2
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![2u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2500,
        })
        .unwrap();
    ev_tx2
        .send(RealtimeEvent::AssistantTurnDone("Сделал тише.".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(
        station.announces.lock().await.len(),
        announces_before,
        "late orphan AssistantAudioChunk from IDLE must be dropped"
    );

    fsm.shutdown_realtime(None).await;
    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_rapid_consecutive_aborts_do_not_trigger_fallback() {
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(vec![], "тише");
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_fallback_local: true,
        codex_realtime_idle_timeout_sec: 15.0,
        ..VoiceConfig::default()
    })
    .await;

    let pcm_frame: Vec<u8> = vec![0x30, 0x08].repeat(320);

    // 4 rapid consecutive "Алиса, тише" aborts (while connect / reconnect tasks are in flight)
    for round in 0..4 {
        assert_eq!(fsm.handle_wake_or_start(true).await, Some(0));
        assert_eq!(fsm.state(), FsmState::Listening);
        if round % 2 == 0 {
            fsm.handle_audio_frame(&pcm_frame).await;
        }
        // Let async connect task start (or interrupt right in the middle of it)
        tokio::time::sleep(Duration::from_millis(20)).await;
        fsm.handle_stop(true).await;
        assert_eq!(fsm.state(), FsmState::Idle, "round {round} must return Idle");

        let snap = store.snapshot(None, None, false);
        assert_ne!(
            snap["voice"]["realtime_status"], "fallback",
            "round {round} rapid abort must NOT put realtime_status into fallback"
        );
        assert!(
            snap["voice"]["realtime_last_fallback_reason"].is_null(),
            "round {round} must not record a fallback reason"
        );
        assert_eq!(
            ml.stt_calls.load(Ordering::SeqCst),
            0,
            "round {round} must not trigger local STT fallback"
        );

        // Space rapid rounds (including one near the 500ms reconnect window)
        let pause_ms = if round == 2 { 520 } else { 60 };
        tokio::time::sleep(Duration::from_millis(pause_ms)).await;
        assert_ne!(
            store.snapshot(None, None, false)["voice"]["realtime_status"],
            "fallback",
            "background reconnect after round {round} must not fall into fallback"
        );
    }

    fsm.shutdown_realtime(None).await;
    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_local_command_does_not_double_execute_with_delegation() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let local_cmds = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
    let local_cmds_cb = Arc::clone(&local_cmds);
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        Some(Arc::new(move |cmd| {
            let log = Arc::clone(&local_cmds_cb);
            Box::pin(async move {
                log.lock().await.push((cmd.action, cmd.value));
                true
            })
        })),
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 15.0,
        ..VoiceConfig::default()
    })
    .await;
    let _ = fsm.ensure_voice_thread().await.unwrap();

    // Case A: delegation is already in flight when UserTranscriptDone("Потише") arrives ->
    // MUST NOT call on_local_media_command (neither on UserTranscriptDone nor on AssistantTurnDone).
    let (ev_tx1, ev_rx1) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx1).await;
    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx1.send(RealtimeEvent::Connected).unwrap();
    ev_tx1
        .send(RealtimeEvent::DelegationStarted {
            step_id: "del-1".to_string(),
        })
        .unwrap();
    ev_tx1
        .send(RealtimeEvent::UserTranscriptDone("Потише".to_string()))
        .unwrap();
    ev_tx1
        .send(RealtimeEvent::AssistantTurnDone("Сделал потише.".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert!(
        local_cmds.lock().await.is_empty(),
        "must NOT call on_local_media_command when realtime_delegation_in_flight == true"
    );

    // Case B: delegation is NOT in flight -> executes on_local_media_command ONCE,
    // shuts down WebRTC session (thread/realtime/stop) so Realtime cannot race to invoke MCP
    // or speak over it, and schedules reconnect.
    fsm.shutdown_realtime(None).await;
    transport.sent.lock().await.clear();
    let announces_before = station.announces.lock().await.len();

    let (ev_tx2, ev_rx2) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx2).await;
    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx2.send(RealtimeEvent::Connected).unwrap();
    ev_tx2
        .send(RealtimeEvent::UserTranscriptDone("Потише".to_string()))
        .unwrap();
    // Simulate racing Realtime events queued right behind UserTranscriptDone
    let _ = ev_tx2.send(RealtimeEvent::DelegationStarted {
        step_id: "del-2".to_string(),
    });
    let _ = ev_tx2.send(RealtimeEvent::AssistantAudioChunk {
        pcm16_48k: vec![2u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
        peak: 2000,
    });
    let _ = ev_tx2.send(RealtimeEvent::AssistantTurnDone("Сделал тише.".to_string()));
    tokio::time::sleep(Duration::from_millis(60)).await;

    assert_eq!(
        *local_cmds.lock().await,
        vec![("volume".to_string(), Some("-10".to_string()))],
        "on_local_media_command must execute exactly once"
    );
    assert!(
        ev_tx2.is_closed(),
        "local command interception must close active realtime session"
    );
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(
        station.announces.lock().await.len(),
        announces_before,
        "Realtime must not speak over intercepted local command"
    );
    assert!(
        transport
            .sent
            .lock()
            .await
            .iter()
            .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("thread/realtime/stop")),
        "local command interception must send thread/realtime/stop"
    );

    // Background reconnect should schedule thread/realtime/start after backoff
    let mut reconnected = false;
    for _ in 0..40 {
        if transport
            .sent
            .lock()
            .await
            .iter()
            .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("thread/realtime/start"))
        {
            reconnected = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        reconnected,
        "local command interception must schedule background realtime reconnect"
    );

    fsm.shutdown_realtime(None).await;
    codex.stop().await;
}

#[tokio::test]
async fn test_proactive_from_idle_requires_delegation_and_disables_followup() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let station = SpyStation::new(Duration::from_millis(20));
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 0.08,
        ..VoiceConfig::default()
    })
    .await;
    // Continuous mode with short FollowUp window: filler/in-flight delegation disables follow-up,
    // while a completed post-delegation reply on Station allows normal follow-up continuation.
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        mode: DialogueMode::Continuous,
        follow_up_min_sec: 0.10,
        follow_up_base_sec: 0.10,
        follow_up_ask_bonus_sec: 0.0,
        follow_up_max_sec: 0.12,
        ..DialogueRuntimeSettings::default()
    })
    .await;
    let _ = fsm.ensure_voice_thread().await.unwrap();

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(fsm.state(), FsmState::Idle);

    // 1. Spontaneous AssistantAudioChunk in IDLE without delegation must be dropped
    ev_tx
        .send(RealtimeEvent::AssistantTranscriptDelta(
            "Спонтанный шум.".to_string(),
        ))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![2u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2200,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Спонтанный шум.".to_string(),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(
        station.announces.lock().await.is_empty(),
        "spontaneous AssistantAudioChunk in IDLE without delegation must be dropped"
    );

    // 2. Legitimate proactive reply after DelegationStarted speaks with start_conversation=false
    //    and returns to IDLE (never FollowUp)
    ev_tx
        .send(RealtimeEvent::DelegationStarted {
            step_id: "del-test".to_string(),
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTranscriptDelta(
            "Проверил статус, всё работает.".to_string(),
        ))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![2u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2200,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Проверил статус, всё работает.".to_string(),
        ))
        .unwrap();
    for _ in 0..40 {
        if station.announces.lock().await.len() == 1 && fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    {
        let anns = station.announces.lock().await;
        assert_eq!(anns.len(), 1, "expected 1 proactive announce (no silent follow-up wav)");
        assert!(
            !anns[0].2,
            "proactive_from_idle announce must force start_conversation=false"
        );
    }
    assert_eq!(
        fsm.state(),
        FsmState::Idle,
        "proactive_from_idle must return to Idle, not FollowUp"
    );

    // 3. Long Codex delegation: tool executes past idle timeout, completes via on_codex_turn_completed,
    //    and final answer arrives inside post-delegation window -> speaks with normal follow-up continuation.
    transport.emit_delta("thr_1", "turn_long", "running").await;
    tokio::time::sleep(Duration::from_millis(140)).await; // exceeds 0.08s idle timeout
    assert_eq!(
        store.snapshot(None, None, false)["voice"]["realtime_status"],
        "connected",
        "long delegation must keep realtime session alive past idle timeout"
    );
    transport.emit_completed("thr_1", "turn_long", None).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![3u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2400,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Задача завершена.".to_string(),
        ))
        .unwrap();
    for _ in 0..40 {
        if station.announces.lock().await.len() == 2 && fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    {
        let anns = station.announces.lock().await;
        assert_eq!(anns.len(), 2);
        assert!(
            anns[1].2,
            "completed post-delegation Station reply should allow follow-up continuation"
        );
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);

    // Wait for short FollowUp window to expire cleanly back to Idle
    for _ in 0..40 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(fsm.state(), FsmState::Idle);

    // 4. Subsequent spontaneous chunk after post-delegation window was consumed must be dropped
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![4u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2400,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(station.announces.lock().await.len(), 2);
    assert_eq!(fsm.state(), FsmState::Idle);

    fsm.shutdown_realtime(None).await;
    codex.stop().await;
}

#[tokio::test]
async fn test_pulsar_wake_sound_suppressed_during_dialogue_and_restored_on_idle_and_reconnect() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::codex::rpc_client::CodexApprovalRequest;
    use engram_core::config::{
        DialogueRuntimeSettings, MediaConfig, SecretString, StationConfig, VoiceConfig,
        VoicePipelineMode,
    };
    use engram_core::dialogue::policy::DialogueMode;
    use engram_core::media_client::MediaClient;
    use engram_core::pulsar_bridge::PulsarBridge;
    use engram_esphome::{
        proto, FrameReader, FrameWriter, MSG_DEVICE_INFO_REQUEST, MSG_DISCONNECT_REQUEST,
        MSG_HELLO_REQUEST, MSG_LIST_ENTITIES_REQUEST, MSG_SUBSCRIBE_STATES_REQUEST,
        MSG_SUBSCRIBE_VOICE_ASSISTANT_REQUEST, MSG_SWITCH_COMMAND_REQUEST,
        MSG_VOICE_ASSISTANT_ANNOUNCE_REQUEST,
    };
    use tokio::net::TcpListener;

    // ---------------------------------------------------------------------
    // Part A: DialogueFsm suppression lifecycle (wake -> FollowUp -> Idle,
    //         abort=true -> Idle, and approval from Idle)
    // ---------------------------------------------------------------------
    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig {
            follow_up_timeout_sec: 0.12,
            approval_timeout_sec: 5.0,
            ..DialogueConfig::default()
        },
        store.clone(),
        FakeMl::new(vec![], "ок"),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 15.0,
        ..VoiceConfig::default()
    })
    .await;
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        mode: DialogueMode::Continuous,
        follow_up_min_sec: 0.12,
        follow_up_base_sec: 0.12,
        follow_up_max_sec: 0.12,
        follow_up_ask_bonus_sec: 0.0,
        ..DialogueRuntimeSettings::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;

    // 1. Wake-word suppresses wake_sound -> stays suppressed through Speaking & FollowUp
    //    -> restored to true on FollowUp silence timeout -> IDLE
    assert_eq!(fsm.handle_wake_or_start(true).await, Some(0));
    assert_eq!(*station.wake_sound_calls.lock().await, vec![false]);

    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![2u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2000,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone("Продолжим?".to_string()))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);
    assert!(
        station.wake_sound_calls.lock().await.iter().all(|&v| !v),
        "wake_sound must remain suppressed (false) while entering/in FollowUp"
    );

    // Wait for FollowUp silence timeout -> Idle -> wake_sound restored to true
    for _ in 0..50 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(
        station.wake_sound_calls.lock().await.last().copied(),
        Some(true),
        "wake_sound must be restored to true on return to Idle"
    );

    // 2. Wake-word -> handle_stop(abort=true) restores wake_sound=true cleanly
    station.wake_sound_calls.lock().await.clear();
    assert_eq!(fsm.handle_wake_or_start(true).await, Some(0));
    assert_eq!(*station.wake_sound_calls.lock().await, vec![false]);
    fsm.handle_stop(true).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(*station.wake_sound_calls.lock().await, vec![false, true]);

    // 3. Approval request from IDLE (no wake-word) suppresses wake_sound strictly BEFORE
    //    announce(..., start_conversation=true), and restores wake_sound=true on Idle.
    station.ordered_events.lock().await.clear();
    let fsm_appr = Arc::clone(&fsm);
    let appr_task = tokio::spawn(async move {
        fsm_appr
            .handle_approval_request(CodexApprovalRequest {
                request_id: json!(42),
                thread_id: "t-bg".to_string(),
                turn_id: None,
                command: "удалить файл".to_string(),
                reason: String::new(),
                raw_params: json!({}),
            })
            .await
    });
    for _ in 0..40 {
        if fsm.state() == FsmState::AwaitingApproval
            && station
                .ordered_events
                .lock()
                .await
                .iter()
                .any(|e| e == "announce:true")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    {
        let evs = station.ordered_events.lock().await;
        let suppress_idx = evs
            .iter()
            .position(|e| e == "wake_sound:false")
            .expect("expected wake_sound:false before approval announce");
        let announce_idx = evs
            .iter()
            .position(|e| e == "announce:true")
            .expect("expected announce:true for approval prompt");
        assert!(
            suppress_idx < announce_idx,
            "wake_sound:false must precede announce:true, got {evs:?}"
        );
    }
    fsm.handle_transcribed_text("подтверждаю").await;
    let dec = appr_task.await.unwrap();
    assert!(dec.approved);
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(
        station.ordered_events.lock().await.last().map(String::as_str),
        Some("wake_sound:true")
    );

    fsm.shutdown_realtime(None).await;
    codex.stop().await;

    // ---------------------------------------------------------------------
    // Part B: Real PulsarBridge over loopback TCP against fake Pulsar v0.7.0
    //         verifying entity discovery, on_connected sync, dedup cache,
    //         FIFO ordering before AnnounceRequest, reconnect reset, and stop()
    // ---------------------------------------------------------------------
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let wire_log = Arc::new(Mutex::new(Vec::<String>::new()));
    let wire_log_srv = Arc::clone(&wire_log);
    let drop_conn_notify = Arc::new(Notify::new());
    let drop_conn_srv = Arc::clone(&drop_conn_notify);
    let conn_count = Arc::new(AtomicUsize::new(0));
    let conn_count_srv = Arc::clone(&conn_count);

    let server_task = tokio::spawn(async move {
        // Handle up to 2 sequential connections (initial connect + reconnect)
        for _ in 0..2 {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let (r, w) = stream.into_split();
            let mut reader = FrameReader::Plaintext(r);
            let mut writer = FrameWriter::Plaintext(w);

            // Handshake (API 1.15, no legacy auth)
            let pkt = reader.read_packet().await.unwrap();
            assert_eq!(pkt.msg_type, MSG_HELLO_REQUEST);
            writer
                .write_message(&proto::HelloResponse {
                    api_version_major: 1,
                    api_version_minor: 15,
                    server_info: "pulsar-0.7.0".into(),
                    name: "station-2".into(),
                    ..Default::default()
                })
                .await
                .unwrap();

            let pkt = reader.read_packet().await.unwrap();
            assert_eq!(pkt.msg_type, MSG_DEVICE_INFO_REQUEST);
            writer
                .write_message(&proto::DeviceInfoResponse {
                    name: "station-2".into(),
                    mac_address: "AA:BB:CC:DD:EE:FF".into(),
                    voice_assistant_feature_flags: 61,
                    ..Default::default()
                })
                .await
                .unwrap();

            let pkt = reader.read_packet().await.unwrap();
            assert_eq!(pkt.msg_type, MSG_LIST_ENTITIES_REQUEST);
            #[allow(deprecated)]
            let wake_switch = proto::ListEntitiesSwitchResponse {
                key: 39,
                object_id: "wake_sound".into(),
                name: "Wake Sound".into(),
                ..Default::default()
            };
            writer.write_message(&wake_switch).await.unwrap();
            writer
                .write_message(&proto::ListEntitiesDoneResponse {})
                .await
                .unwrap();

            let pkt = reader.read_packet().await.unwrap();
            assert_eq!(pkt.msg_type, MSG_SUBSCRIBE_STATES_REQUEST);
            let pkt = reader.read_packet().await.unwrap();
            assert_eq!(pkt.msg_type, MSG_SUBSCRIBE_VOICE_ASSISTANT_REQUEST);

            conn_count_srv.fetch_add(1, Ordering::SeqCst);

            loop {
                tokio::select! {
                    _ = drop_conn_srv.notified() => {
                        break;
                    }
                    res = reader.read_packet() => {
                        let Ok(pkt) = res else {
                            break;
                        };
                        if pkt.msg_type == MSG_SWITCH_COMMAND_REQUEST {
                            let cmd: proto::SwitchCommandRequest = pkt.decode_message().unwrap();
                            wire_log_srv
                                .lock()
                                .await
                                .push(format!("switch:{}:{}", cmd.key, cmd.state));
                        } else if pkt.msg_type == MSG_VOICE_ASSISTANT_ANNOUNCE_REQUEST {
                            let req: proto::VoiceAssistantAnnounceRequest =
                                pkt.decode_message().unwrap();
                            wire_log_srv
                                .lock()
                                .await
                                .push(format!("announce:{}", req.start_conversation));
                            let _ = writer
                                .write_message(&proto::VoiceAssistantAnnounceFinished {
                                    success: true,
                                })
                                .await;
                        } else if pkt.msg_type == MSG_DISCONNECT_REQUEST {
                            wire_log_srv.lock().await.push("disconnect".to_string());
                            let _ = writer.write_message(&proto::DisconnectResponse {}).await;
                            break;
                        }
                    }
                }
            }
        }
    });

    let p_store = StateStore::new(false);
    let media_client = Arc::new(MediaClient::new(&MediaConfig::default()).unwrap());
    let station_cfg = StationConfig {
        ip: SecretString::secret("127.0.0.1"),
        esphome_port: addr.port(),
        reconnect_min_sec: 0.05,
        reconnect_max_sec: 0.1,
        mock_mode: false,
        ..StationConfig::default()
    };
    let bridge = PulsarBridge::new(station_cfg, p_store.clone(), media_client);
    bridge.start().await;

    // Wait for connection #1 and on_connected unconditional wake_sound=true sync
    for _ in 0..60 {
        if !wire_log.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        *wire_log.lock().await,
        vec!["switch:39:true"],
        "on_connected must unconditionally sync wake_sound=true"
    );

    // Deduplication: redundant set_wake_sound(true) sends nothing;
    // redundant set_wake_sound(false) twice sends only ONE switch:39:false
    bridge.set_wake_sound(true).await;
    bridge.set_wake_sound(false).await;
    bridge.set_wake_sound(false).await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        *wire_log.lock().await,
        vec!["switch:39:true", "switch:39:false"],
        "PulsarBridge must deduplicate identical wake_sound commands"
    );

    // Restore to true, then announce(start_conversation=true) must enqueue switch:39:false
    // strictly BEFORE VoiceAssistantAnnounceRequest on the FIFO channel
    bridge.set_wake_sound(true).await;
    assert!(
        bridge
            .announce("http://127.0.0.1/clip.wav", "Hi", true, Duration::from_secs(5))
            .await
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        *wire_log.lock().await,
        vec![
            "switch:39:true",
            "switch:39:false",
            "switch:39:true",
            "switch:39:false",
            "announce:true",
        ],
        "SwitchCommand(wake_sound=false) must arrive strictly before AnnounceRequest(start_conversation=true)"
    );

    // Disconnect while wake_sound=false -> reconnect must reset cache and unconditionally sync switch:39:true
    wire_log.lock().await.clear();
    drop_conn_notify.notify_one();
    for _ in 0..80 {
        if conn_count.load(Ordering::SeqCst) >= 2 && !wire_log.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        *wire_log.lock().await,
        vec!["switch:39:true"],
        "reconnect on_connected must reset cache and unconditionally sync wake_sound=true"
    );

    // Set wake_sound=false then stop() -> graceful shutdown restores wake_sound=true before DisconnectRequest
    bridge.set_wake_sound(false).await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    bridge.stop().await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    {
        let log = wire_log.lock().await;
        assert!(
            log.len() >= 4
                && log[0] == "switch:39:true"
                && log[1] == "switch:39:false"
                && log[2] == "switch:39:true"
                && log[3] == "disconnect",
            "graceful stop() must restore wake_sound=true strictly before disconnect, got: {log:?}"
        );
    }

    server_task.abort();
}

#[tokio::test]
async fn test_realtime_abort_race_with_queued_closed_and_error_returns_idle() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    // Publisher whose abort_clip signals when handle_stop releases its first lock,
    // allowing queued Closed / Error(Fatal) events to run in the exact race window
    // between handle_stop's lock and finish_detached_realtime_shutdown.
    struct RaceAbortPublisher {
        abort_entered: Arc<Notify>,
        allow_abort_finish: Arc<Notify>,
        seq: AtomicUsize,
    }
    #[async_trait]
    impl AudioClipPublisher for RaceAbortPublisher {
        fn create_stream_clip(&self, _sr: u32) -> (String, String) {
            let n = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
            (format!("race-clip-{n}"), format!("http://127.0.0.1/race-{n}.wav"))
        }
        fn create_static_wav_clip(&self, _pcm16: &[u8], _sr: u32) -> (String, String) {
            let n = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
            (format!("race-static-{n}"), format!("http://127.0.0.1/race-s-{n}.wav"))
        }
        async fn push_pcm_chunk(&self, _clip_id: &str, _pcm16: Vec<u8>) {}
        async fn finish_clip(&self, _clip_id: &str) {}
        async fn abort_clip(&self, _clip_id: &str) {
            self.abort_entered.notify_one();
            self.allow_abort_finish.notified().await;
        }
    }

    for is_error_case in [false, true] {
        let store = StateStore::new(false);
        let transport = InMemoryMockCodexTransport::new(false);
        let codex = CodexRpcClient::new(
            CodexConfig {
                mock_mode: false,
                ..CodexConfig::default()
            },
            Some(store.clone()),
            Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
        );
        codex.start().await.unwrap();

        let abort_entered = Arc::new(Notify::new());
        let allow_abort_finish = Arc::new(Notify::new());
        let publisher = Arc::new(RaceAbortPublisher {
            abort_entered: Arc::clone(&abort_entered),
            allow_abort_finish: Arc::clone(&allow_abort_finish),
            seq: AtomicUsize::new(0),
        });
        let station = SpyStation::new(Duration::from_secs(5));
        let duck_events = Arc::new(Mutex::new(Vec::<bool>::new()));
        let duck_cb = Arc::clone(&duck_events);

        let fsm = DialogueFsm::new(
            DialogueConfig::default(),
            store.clone(),
            FakeMl::new(vec![], "тише"),
            Arc::clone(&codex),
            Arc::clone(&station) as Arc<dyn StationBridge>,
            Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
            None,
            Some(Arc::new(move |active| {
                let log = Arc::clone(&duck_cb);
                Box::pin(async move {
                    log.lock().await.push(active);
                })
            })),
            None,
            true,
        )
        .await;
        fsm.configure_voice(VoiceConfig {
            pipeline_mode: VoicePipelineMode::CodexRealtime,
            codex_realtime_fallback_local: true,
            codex_realtime_idle_timeout_sec: 15.0,
            ..VoiceConfig::default()
        })
        .await;
        let _ = fsm.ensure_voice_thread().await.unwrap();

        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        fsm.attach_realtime_event_stream_for_test(ev_rx).await;
        ev_tx.send(RealtimeEvent::Connected).unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;

        // Start a listening turn with audio frames + active clip (e.g. from prior announce/stream)
        assert_eq!(fsm.handle_wake_or_start(true).await, Some(0));
        let pcm_frame: Vec<u8> = vec![0x40, 0x10].repeat(320);
        fsm.handle_audio_frame(&pcm_frame).await;
        // Inject an active stream clip via a FollowUp/Speaking transition? Instead, test both:
        // 1) Directly race handle_stop(true) with a queued Closed/Error event.
        //    To also exercise the abort_clip await window, first create a clip in FollowUp:
        ev_tx
            .send(RealtimeEvent::AssistantAudioChunk {
                pcm16_48k: vec![2u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
                peak: 2000,
            })
            .unwrap();
        for _ in 0..40 {
            if fsm.state() == FsmState::Speaking {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(fsm.state(), FsmState::Speaking);

        // Fresh wake-word barge-in creates Listening + active stream? No, barge-in aborts the old clip.
        // Release the abort_clip gate during barge-in first:
        allow_abort_finish.notify_one();
        assert_eq!(fsm.handle_wake_or_start(true).await, Some(0));
        assert_eq!(fsm.state(), FsmState::Listening);
        fsm.handle_audio_frame(&pcm_frame).await;
        station.wake_sound_calls.lock().await.clear();
        transport.sent.lock().await.clear();

        // Queue Closed (or fatal Error) directly into event_rx BEFORE calling handle_stop(true)
        // without yielding, so the event is already queued while handle_stop runs its lock/detach/shutdown.
        if is_error_case {
            let _ = ev_tx.send(RealtimeEvent::Error(
                "fatal transport drop during abort".to_string(),
            ));
        } else {
            let _ = ev_tx.send(RealtimeEvent::Closed(Some(
                "closed_during_abort_race".to_string(),
            )));
        }
        fsm.handle_stop(true).await;
        tokio::time::sleep(Duration::from_millis(30)).await;

        assert_eq!(
            fsm.state(),
            FsmState::Idle,
            "is_error_case={is_error_case}: FSM must return to IDLE"
        );
        assert!(
            !store.snapshot(None, None, false)["media"]["ducking_active"]
                .as_bool()
                .unwrap_or(true),
            "is_error_case={is_error_case}: ducking must be false"
        );
        assert_eq!(
            station.wake_sound_calls.lock().await.last().copied(),
            Some(true),
            "is_error_case={is_error_case}: wake_sound must be restored to true"
        );
        let rt_status = store.snapshot(None, None, false)["voice"]["realtime_status"]
            .as_str()
            .unwrap_or("")
            .to_string();
        assert!(
            rt_status != "fallback" && rt_status != "error",
            "is_error_case={is_error_case}: realtime_status must not be fallback/error, got {rt_status}"
        );

        // Verify reconnect is scheduled (~500ms backoff)
        let mut reconnect_started = false;
        for _ in 0..40 {
            if transport
                .sent
                .lock()
                .await
                .iter()
                .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("thread/realtime/start"))
            {
                reconnect_started = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            reconnect_started,
            "is_error_case={is_error_case}: reconnect must be scheduled after abort race"
        );

        fsm.shutdown_realtime(None).await;
        codex.stop().await;
    }
}

#[tokio::test]
async fn test_realtime_late_user_transcript_after_fast_mcp_delegation_does_not_duplicate_or_cutoff() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let local_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
    let local_cmds_cb = Arc::clone(&local_cmds);
    let station = SpyStation::new(Duration::from_millis(40));
    let publisher = SpyPublisher::new();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        Some(Arc::new(move |cmd| {
            let log = Arc::clone(&local_cmds_cb);
            Box::pin(async move {
                log.lock().await.push(cmd.action);
                true
            })
        })),
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 15.0,
        ..VoiceConfig::default()
    })
    .await;
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        mode: DialogueMode::Off,
        ..DialogueRuntimeSettings::default()
    })
    .await;
    let _ = fsm.ensure_voice_thread().await.unwrap();

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    fsm.begin_realtime_turn_for_test(&[]).await;

    // 1. Fast LAN MCP delegation starts and completes BEFORE UserTranscriptDone arrives
    ev_tx
        .send(RealtimeEvent::DelegationStarted {
            step_id: "del-test".to_string(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    transport.emit_completed("thr_1", "turn_fast_mcp", None).await;
    tokio::time::sleep(Duration::from_millis(15)).await;

    // 2. GPT begins speaking its reply
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![2u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2200,
        })
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::Speaking {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(fsm.state(), FsmState::Speaking);

    // 3. Late UserTranscriptDone("Потише") arrives during GPT speech
    ev_tx
        .send(RealtimeEvent::UserTranscriptDone("Потише".to_string()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    assert!(
        local_cmds.lock().await.is_empty(),
        "late UserTranscriptDone after fast MCP delegation must NOT duplicate local media command"
    );
    assert!(
        publisher.aborted.lock().await.is_empty(),
        "late UserTranscriptDone after fast MCP delegation must NOT abort GPT audio clip"
    );
    assert!(
        !ev_tx.is_closed(),
        "late UserTranscriptDone after fast MCP delegation must NOT tear down WebRTC session"
    );
    assert_eq!(
        fsm.state(),
        FsmState::Speaking,
        "GPT speech must continue uninterrupted"
    );

    // 4. GPT finishes speaking cleanly -> returns to Idle without firing fallback local command
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone("Сделал потише.".to_string()))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(local_cmds.lock().await.is_empty());
    assert!(publisher.aborted.lock().await.is_empty());
    assert_eq!(station.announces.lock().await.len(), 1);

    fsm.shutdown_realtime(None).await;
    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_proactive_window_reset_on_new_turn_and_sync_reply_and_idle_timer_on_return_to_idle() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 0.12,
        ..VoiceConfig::default()
    })
    .await;
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        mode: DialogueMode::Off,
        ..DialogueRuntimeSettings::default()
    })
    .await;
    let _ = fsm.ensure_voice_thread().await.unwrap();

    // Case A: Synchronous delegation reply completes inside the turn -> AssistantTurnDone clears
    // realtime_proactive_allowed_until when !realtime_delegation_in_flight, so a subsequent
    // spontaneous AssistantAudioChunk in IDLE is dropped.
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    assert_eq!(fsm.handle_wake_or_start(true).await, Some(0));

    ev_tx
        .send(RealtimeEvent::DelegationStarted {
            step_id: "del-test".to_string(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    transport.emit_completed("thr_1", "turn_sync", None).await;
    tokio::time::sleep(Duration::from_millis(10)).await;

    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![2u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2000,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone("Готово.".to_string()))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::Idle && station.announces.lock().await.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(station.announces.lock().await.len(), 1);

    // Spontaneous audio chunk in IDLE must be dropped (proactive window cleared on AssistantTurnDone)
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![3u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2400,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(35)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(
        station.announces.lock().await.len(),
        1,
        "spontaneous chunk after synchronous AssistantTurnDone must be dropped"
    );

    // Case B: New user turn start from IDLE (need_abort=false) unconditionally clears any pending
    // post-delegation proactive window.
    transport.emit_completed("thr_1", "turn_bg_stale", None).await;
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(fsm.handle_wake_or_start(true).await, Some(0));
    assert_eq!(fsm.state(), FsmState::Listening);
    // End turn via empty transcribed text -> return_to_idle (does NOT clear proactive window itself),
    // proving handle_wake_or_start(true) from IDLE unconditionally cleared the stale window.
    fsm.handle_transcribed_text("").await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(!ev_tx.is_closed());

    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![4u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2400,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(35)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(
        station.announces.lock().await.len(),
        1,
        "new turn from IDLE must clear stale realtime_proactive_allowed_until"
    );

    // Case C (Finding 4): Active realtime session attached while non-Idle (e.g. reconnected during
    // FollowUp/Listening) gets an idle teardown timer scheduled automatically upon return_to_idle().
    fsm.shutdown_realtime(None).await;
    let (ev_tx2, ev_rx2) = mpsc::unbounded_channel();
    // Simulate local turn in Listening, then realtime session attaches while non-Idle (no idle timer yet)
    fsm.begin_realtime_turn_for_test(&[]).await;
    fsm.attach_realtime_event_stream_for_test(ev_rx2).await;
    ev_tx2.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    // Trigger return_to_idle via empty handle_transcribed_text (does NOT explicitly call schedule_realtime_idle_teardown)
    fsm.handle_transcribed_text("").await;
    assert_eq!(fsm.state(), FsmState::Idle);

    // Wait past 0.12s idle timeout -> return_to_idle must have scheduled idle teardown
    for _ in 0..40 {
        if ev_tx2.is_closed() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        ev_tx2.is_closed(),
        "return_to_idle must schedule realtime idle teardown when active realtime session lacks an idle timer"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_handle_stop_abort_cancels_thinking_state() {
    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(
        vec![VadDecision {
            state: VadState::SpeechEnded,
            speech_prob: 0.1,
            should_finalize: true,
            reason: "silence_end".into(),
        }],
        "покажи что-нибудь",
    );
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    assert_eq!(fsm.handle_wake_or_start(true).await, Some(0));
    assert_eq!(fsm.state(), FsmState::Listening);

    // Speech end moves FSM into Thinking before Pulsar cancels the pipeline with VoiceStop(abort=true)
    fsm.handle_audio_frame(&vec![10u8; 3200]).await;
    assert_eq!(fsm.state(), FsmState::Thinking);

    // Non-abort handle_stop(false) during Thinking stays in Thinking (ignores late audio.end)
    fsm.handle_stop(false).await;
    assert_eq!(fsm.state(), FsmState::Thinking);

    // Abort handle_stop(true) during Thinking cancels the in-flight turn and returns to Idle
    fsm.handle_stop(true).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(station.run_ends.load(Ordering::SeqCst) >= 1);

    codex.stop().await;
}

#[tokio::test]
async fn test_web_live_voice_routes_audio_to_browser_and_keeps_station_silent() {
    use engram_core::dialogue::fsm::WebVoiceOutEvent;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(
        vec![VadDecision {
            state: VadState::SpeechEnded,
            speech_prob: 0.1,
            should_finalize: true,
            reason: "silence_end".into(),
        }],
        "привет тест",
    );
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    let (session_id, mut out_rx) = fsm.start_web_live_session().await;
    assert_eq!(fsm.state(), FsmState::Listening);

    // Station 2 audio frames must be ignored while web live mic is active
    fsm.handle_audio_frame(&vec![42u8; 3200]).await;
    assert_eq!(fsm.state(), FsmState::Listening);

    // Browser PCM16 frame triggers Local VAD -> STT -> Codex -> streaming TTS over WebVoiceOutEvent
    fsm.handle_web_audio_frame(session_id, &vec![42u8; 3200]).await;
    let wait_turn = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < wait_turn && fsm.voice_thread_id().await.is_none() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(fsm.state(), FsmState::Thinking);

    transport
        .emit_delta("thr_1", "trn_1", "Привет! Я тебя слышу в реальном времени.")
        .await;
    transport.emit_completed("thr_1", "trn_1", None).await;

    let mut saw_audio_start = false;
    let mut saw_audio_chunk = false;
    let mut saw_audio_end = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && !saw_audio_end {
        match tokio::time::timeout(Duration::from_millis(200), out_rx.recv()).await {
            Ok(Some(WebVoiceOutEvent::AudioStart { sample_rate })) => {
                assert!(sample_rate > 0);
                saw_audio_start = true;
            }
            Ok(Some(WebVoiceOutEvent::AudioChunk(bytes))) => {
                if !bytes.is_empty() {
                    saw_audio_chunk = true;
                }
            }
            Ok(Some(WebVoiceOutEvent::AudioEnd)) => {
                saw_audio_end = true;
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }

    assert!(saw_audio_start, "Expected AudioStart event for web client");
    assert!(saw_audio_chunk, "Expected streamed PCM16 chunk for web client");
    assert!(saw_audio_end, "Expected AudioEnd event for web client");
    assert!(
        station.announces.lock().await.is_empty(),
        "Station 2 must stay completely silent during web live session"
    );

    // Browser finishes playback -> FSM automatically resumes Listening while live mic is ON
    fsm.notify_web_playback_done(session_id).await;
    let wait_listen = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < wait_listen && fsm.state() != FsmState::Listening {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(fsm.state(), FsmState::Listening);

    // Turning off the live mic cleanly returns FSM to Idle
    fsm.stop_web_live_session(session_id).await;
    assert_eq!(fsm.state(), FsmState::Idle);

    codex.stop().await;
}

#[tokio::test]
async fn test_web_live_disconnect_never_plays_on_station_for_proactive_or_background_notifications() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::fsm::ResponseAudioTarget;
    use engram_core::dialogue::notifications::GentleNotificationQueue;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 15.0,
        ..VoiceConfig::default()
    })
    .await;
    let _ = fsm.ensure_voice_thread().await.unwrap();

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;

    // 1. User starts a Web Live Voice session (e.g. from phone)
    let (session_id, _out_rx) = fsm.start_web_live_session().await;
    assert_eq!(
        fsm.last_user_audio_target().await,
        ResponseAudioTarget::WebLive(session_id)
    );

    // Codex starts delegating a task while the web session is active
    ev_tx
        .send(RealtimeEvent::DelegationStarted {
            step_id: "del-test".to_string(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;

    // 2. User locks their phone -> WebSocket disconnects
    fsm.stop_web_live_session(session_id).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(
        fsm.last_user_audio_target().await,
        ResponseAudioTarget::WebLive(session_id),
        "last_user_audio_target must stay pinned to the originating WebLive session after disconnect"
    );

    // 3. Delegation finishes and Codex Realtime sends proactive audio while FSM is Idle
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![4u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2400,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Ответ готов после блокировки телефона.".to_string(),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(
        station.announces.lock().await.is_empty(),
        "Proactive reply for a disconnected WebLive session must NEVER play on Station 2"
    );

    // 4. Background task spawned during that WebLive session completes later via GentleNotificationQueue
    let fsm_for_state = Arc::clone(&fsm);
    let fsm_for_idle = Arc::clone(&fsm);
    let fsm_for_speak = Arc::clone(&fsm);
    let store_for_speak = store.clone();
    let notif = Arc::new(GentleNotificationQueue::new_with_target(
        Arc::new(move || fsm_for_state.state()),
        Arc::new(move || fsm_for_idle.idle_since()),
        Arc::new(move |phrase, target| {
            let f = Arc::clone(&fsm_for_speak);
            let st = store_for_speak.clone();
            Box::pin(async move {
                st.add_transcript("assistant", &phrase, None);
                f.speak_one_shot_for_target(&phrase, false, target).await
            })
        }),
        0.0,
        0.0,
        8,
    ));
    notif.enqueue_with_target(
        "worker_web_1",
        "Проверка логов",
        "completed",
        "Готово",
        ResponseAudioTarget::WebLive(session_id),
    );
    notif.enqueue_with_target(
        "worker_chat_1",
        "Чат задача",
        "completed",
        "Готово",
        ResponseAudioTarget::None,
    );
    assert!(notif.flush_if_ready().await);
    assert!(
        station.announces.lock().await.is_empty(),
        "Background task notifications from WebLive (disconnected) or Web Chat must NEVER play on Station 2"
    );

    // Transcripts must still be recorded for the user to read when unlocking their device
    let snap = store.snapshot(None, None, false);
    let transcripts = snap["dialogue"]["transcript"].as_array().unwrap();
    assert!(
        transcripts.iter().any(|t| {
            t["text"]
                .as_str()
                .is_some_and(|s| s.contains("Ответ готов после блокировки телефона."))
        }),
        "Proactive reply text must still be recorded in transcript when audio is suppressed"
    );
    assert!(
        transcripts.iter().any(|t| {
            t["text"]
                .as_str()
                .is_some_and(|s| s.contains("Проверка логов"))
        }),
        "Background task summary must still be saved to transcript"
    );

    fsm.shutdown_realtime(None).await;
    codex.stop().await;
}

#[tokio::test]
async fn test_web_live_disconnect_during_thinking_preserves_codex_turn_and_silences_station() {
    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let ml = FakeMl::new(
        vec![VadDecision {
            state: VadState::SpeechEnded,
            speech_prob: 0.1,
            should_finalize: true,
            reason: "silence_end".into(),
        }],
        "сделай ревью кода",
    );
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    let (session_id, out_rx) = fsm.start_web_live_session().await;
    drop(out_rx);
    fsm.handle_web_audio_frame(session_id, &vec![200u8; 3200]).await;

    for _ in 0..60 {
        if fsm.state() == FsmState::Thinking && fsm.active_turn_id().await.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(fsm.state(), FsmState::Thinking);
    let tid = fsm.voice_thread_id().await.expect("voice_thread_id");
    let turn_id = fsm.active_turn_id().await.expect("active_turn_id");

    // User locks their phone while Codex is still Thinking
    fsm.stop_web_live_session(session_id).await;

    // Codex must NOT have received turn/interrupt!
    let interrupted = transport
        .sent
        .lock()
        .await
        .iter()
        .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("turn/interrupt"));
    assert!(
        !interrupted,
        "Locking phone during Thinking must NOT interrupt the in-flight Codex turn"
    );

    // Codex finishes thinking and emits the reply
    transport
        .emit_delta(&tid, &turn_id, "Ревью завершено, всё чисто.")
        .await;
    transport.emit_completed(&tid, &turn_id, None).await;

    for _ in 0..40 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(
        station.announces.lock().await.is_empty(),
        "Reply completed after phone lock must NEVER play on Station 2"
    );

    let snap = store.snapshot(None, None, false);
    let transcripts = snap["dialogue"]["transcript"].as_array().unwrap();
    assert!(
        transcripts.iter().any(|t| {
            t["role"] == "assistant"
                && t["text"]
                    .as_str()
                    .is_some_and(|s| s.contains("Ревью завершено, всё чисто."))
        }),
        "Completed reply must still be saved to chat transcript"
    );

    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_watchdog_skips_silero_vad_fallback_below_noise_gate_peak() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    // Even if Silero VAD would falsely confirm speech, audio below noise_gate_peak=55
    // must return to Idle without probing Silero VAD or falling back to local STT+TTS.
    let ml = FakeMl::new(
        vec![VadDecision {
            state: VadState::Speaking,
            speech_prob: 0.9,
            should_finalize: false,
            reason: "false_positive_hum".into(),
        }],
        "ложное срабатывание",
    );
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        vad_no_speech_timeout_sec: 0.06,
        codex_realtime_fallback_local: true,
        codex_realtime_noise_gate_peak: 55,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;

    // Room silence with raw_peak = 30 (< noise_gate_peak = 55)
    let quiet_samples: Vec<i16> = vec![30i16; 3200];
    let mut quiet_bytes = Vec::with_capacity(quiet_samples.len() * 2);
    for s in quiet_samples {
        quiet_bytes.extend_from_slice(&s.to_le_bytes());
    }
    fsm.begin_realtime_turn_for_test(&quiet_bytes).await;
    assert_eq!(fsm.state(), FsmState::Listening);

    for _ in 0..40 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(
        ml.stt_calls.load(Ordering::SeqCst),
        0,
        "Room silence below noise_gate_peak must NOT trigger local STT fallback"
    );
    assert!(
        store.snapshot(None, None, false)["voice"]["realtime_last_fallback_reason"].is_null(),
        "Room silence below noise_gate_peak must NOT set realtime_last_fallback_reason"
    );

    fsm.shutdown_realtime(None).await;
    codex.stop().await;
}

#[tokio::test]
async fn test_codex_thread_start_resume_payloads_realtime_start_and_config_toml_render() {
    use engram_core::codex::rpc_client::RealtimeStartParams;

    let transport = InMemoryMockCodexTransport::new(false);
    let client = CodexRpcClient::new(
        CodexConfig {
            working_model: "gpt-6.3-astra".to_string(),
            voice_service_tier: "fast".to_string(),
            interactive_effort: "medium".to_string(),
            reasoning_summary: "detailed".to_string(),
            ..CodexConfig::default()
        },
        None,
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    client.start().await.unwrap();

    // 1. thread/start carries model, serviceTier, config.model_reasoning_effort/summary,
    //    developerInstructions, and omits dead "instructions"/"metadata" fields.
    let tid = client
        .start_thread_with_options(
            "You are ENGRAM.",
            None,
            Some("gpt-6.3-astra"),
            Some("fast"),
        )
        .await
        .unwrap();
    assert_eq!(tid, "thr_1");

    // 2. thread/resume carries excludeTurns: true, model, serviceTier, config.*, developerInstructions.
    let resumed = client
        .resume_thread_with_options(
            &tid,
            "Resumed instructions.",
            None,
            Some("gpt-6.3-astra"),
            Some("fast"),
            Some("low"),
            Some("concise"),
        )
        .await
        .unwrap();
    assert_eq!(resumed, "thr_1");

    // 3. thread/realtime/start omits "voice" (voice is configured in config.toml [realtime]).
    client
        .realtime_start(RealtimeStartParams {
            thread_id: tid.clone(),
            sdp: "v=0\r\n".to_string(),
            prompt: Some("Be concise.".to_string()),
        })
        .await
        .unwrap();

    {
        let sent = transport.sent.lock().await;
        let ts = sent
            .iter()
            .find(|m| m.get("method").and_then(|v| v.as_str()) == Some("thread/start"))
            .expect("missing thread/start");
        assert_eq!(ts["params"]["model"], "gpt-6.3-astra");
        assert_eq!(ts["params"]["serviceTier"], "fast");
        assert_eq!(ts["params"]["developerInstructions"], "You are ENGRAM.");
        assert_eq!(ts["params"]["config"]["model_reasoning_effort"], "medium");
        assert_eq!(ts["params"]["config"]["model_reasoning_summary"], "detailed");
        assert!(ts["params"].get("instructions").is_none());
        assert!(ts["params"].get("metadata").is_none());

        let tr = sent
            .iter()
            .find(|m| m.get("method").and_then(|v| v.as_str()) == Some("thread/resume"))
            .expect("missing thread/resume");
        assert_eq!(tr["params"]["threadId"], "thr_1");
        assert_eq!(tr["params"]["excludeTurns"], true);
        assert_eq!(tr["params"]["model"], "gpt-6.3-astra");
        assert_eq!(tr["params"]["serviceTier"], "fast");
        assert_eq!(tr["params"]["developerInstructions"], "Resumed instructions.");
        assert_eq!(tr["params"]["config"]["model_reasoning_effort"], "low");
        assert_eq!(tr["params"]["config"]["model_reasoning_summary"], "concise");
        assert!(tr["params"].get("instructions").is_none());
        assert!(tr["params"].get("metadata").is_none());

        let rt = sent
            .iter()
            .find(|m| m.get("method").and_then(|v| v.as_str()) == Some("thread/realtime/start"))
            .expect("missing thread/realtime/start");
        assert_eq!(rt["params"]["version"], "v3");
        assert_eq!(rt["params"]["outputModality"], "audio");
        assert_eq!(rt["params"]["transport"]["type"], "webrtc");
        assert_eq!(rt["params"]["prompt"], "Be concise.");
        assert!(
            rt["params"].get("voice").is_none(),
            "thread/realtime/start must not send legacy top-level 'voice'"
        );
    }

    // 4. config.toml rendering includes [realtime]\nvoice = "..."
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("codex_home/config.toml");
    let real_tpl = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../core/config/codex_config.toml.template");
    let default_env = HashMap::new();
    assert!(render_codex_config_toml(&real_tpl, &out, &default_env).unwrap());
    let default_rendered = std::fs::read_to_string(&out).unwrap();
    assert!(
        default_rendered.contains("[realtime]\nvoice = \"marin\""),
        "expected default [realtime] voice in config.toml, got:\n{default_rendered}"
    );

    let custom_env = HashMap::from([(
        "CODEX_REALTIME_VOICE".to_string(),
        "cedar".to_string(),
    )]);
    assert!(render_codex_config_toml(&real_tpl, &out, &custom_env).unwrap());
    let custom_rendered = std::fs::read_to_string(&out).unwrap();
    assert!(
        custom_rendered.contains("[realtime]\nvoice = \"cedar\""),
        "expected custom [realtime] voice in config.toml, got:\n{custom_rendered}"
    );

    client.stop().await;
}

#[tokio::test]
async fn test_realtime_fast_delegation_race_preserves_proactive_window_and_records_delegation_ms() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    // 80ms announce delay creates a deterministic window where on_codex_turn_completed
    // arrives DURING filler playback before the filler announce finishes.
    let station = SpyStation::new(Duration::from_millis(80));
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 10.0,
        ..VoiceConfig::default()
    })
    .await;
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        mode: DialogueMode::Continuous,
        follow_up_min_sec: 0.15,
        follow_up_base_sec: 0.15,
        follow_up_ask_bonus_sec: 0.0,
        follow_up_max_sec: 0.20,
        ..DialogueRuntimeSettings::default()
    })
    .await;
    let tid = fsm.ensure_voice_thread().await.unwrap();
    assert_eq!(tid, "thr_1");

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    ev_tx
        .send(RealtimeEvent::UserTranscriptDone(
            "Проверь статус сервера".to_string(),
        ))
        .unwrap();

    // 1. Delegation starts, then Realtime plays a filler phrase on Station 2.
    ev_tx
        .send(RealtimeEvent::DelegationStarted {
            step_id: "del-fast".to_string(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    ev_tx
        .send(RealtimeEvent::AssistantTranscriptDelta(
            "Секунду, сейчас проверю.".to_string(),
        ))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![2u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2200,
        })
        .unwrap();
    for _ in 0..20 {
        if fsm.state() == FsmState::Speaking {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(fsm.state(), FsmState::Speaking);

    // 2. Fast delegation completes DURING filler playback!
    transport
        .emit_completed(&tid, "turn_fast_delegation", None)
        .await;
    tokio::time::sleep(Duration::from_millis(10)).await;

    // 3. Filler turn finishes while Station 2 finishes playing the filler clip.
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Секунду, сейчас проверю.".to_string(),
        ))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        fsm.state(),
        FsmState::Idle,
        "filler turn must return to Idle and NOT enter premature FollowUp when delegation finished mid-filler"
    );
    {
        let anns = station.announces.lock().await;
        assert_eq!(anns.len(), 1);
        assert!(
            !anns[0].2,
            "filler announce must keep start_conversation=false"
        );
    }

    // 4. Astra's subsequent proactive real answer arrives -> must NOT be dropped
    //    (realtime_proactive_allowed_until was preserved) and must open FollowUp afterward.
    ev_tx
        .send(RealtimeEvent::AssistantTranscriptDelta(
            "Сервер работает штатно, нагрузка 12 процентов.".to_string(),
        ))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![3u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2400,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Сервер работает штатно, нагрузка 12 процентов.".to_string(),
        ))
        .unwrap();
    for _ in 0..50 {
        if station.announces.lock().await.len() == 2 && fsm.state() == FsmState::FollowUp {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    {
        let anns = station.announces.lock().await;
        assert_eq!(
            anns.len(),
            2,
            "proactive real answer must play on Station 2 after filler"
        );
        assert!(
            anns[1].2,
            "FollowUp must open (start_conversation=true) after Astra's real answer"
        );
    }
    assert_eq!(fsm.state(), FsmState::FollowUp);

    // 5. delegation_ms is recorded while local llm_first_token_ms stays None.
    let snap = store.snapshot(None, None, false);
    let lat = &snap["dialogue"]["latencies"];
    assert!(
        lat["delegation_ms"].as_f64().is_some_and(|v| v >= 0.0),
        "expected delegation_ms to be recorded, got: {lat}"
    );
    assert!(
        lat["llm_first_token_ms"].is_null(),
        "llm_first_token_ms must remain None for realtime delegation turns, got: {lat}"
    );

    fsm.shutdown_realtime(None).await;
    codex.stop().await;
}

#[tokio::test]
async fn test_warm_webrtc_idle_compaction_tears_down_compacts_and_rewarms() {
    use engram_core::codex::realtime_webrtc::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            voice_thread_compact_tokens: 1_000,
            voice_thread_rotate_max_tokens: 50_000,
            voice_thread_maintenance_idle_sec: 0.05,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 60.0,
        ..VoiceConfig::default()
    })
    .await;
    let tid = fsm.ensure_voice_thread().await.unwrap();
    assert_eq!(tid, "thr_1");

    // Record one completed turn on thr_1 before attaching warm WebRTC so turns_since_compact >= 1.
    transport.emit_completed(&tid, "turn-prior-1", None).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Warm WebRTC stays connected in Idle
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(
        store.snapshot(None, None, false)["voice"]["realtime_status"],
        "connected"
    );

    // Token usage exceeds compact_tokens (1500 >= 1000)
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": tid,
            "turnId": "turn-usage-1",
            "tokenUsage": {
                "last": { "inputTokens": 1500, "cachedInputTokens": 0, "outputTokens": 100, "totalTokens": 1600 },
                "total": { "inputTokens": 1500, "outputTokens": 100 }
            }
        }
    }));
    tokio::time::sleep(Duration::from_millis(25)).await;

    // Schedule idle maintenance -> after 50ms, tears down WebRTC and runs thread/compact/start
    fsm.schedule_voice_thread_maintenance().await;
    let mut saw_compact = false;
    for _ in 0..60 {
        let sent = transport.sent.lock().await;
        if sent
            .iter()
            .any(|m| m.get("method").and_then(|v| v.as_str()) == Some("thread/compact/start"))
        {
            saw_compact = true;
            break;
        }
        drop(sent);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        saw_compact,
        "expected thread/compact/start after maintenance_idle_sec while warm WebRTC was idle; record={:?}, sent={:?}",
        fsm.voice_thread_record().await,
        transport.sent.lock().await.iter().filter_map(|m| m.get("method")).collect::<Vec<_>>()
    );

    {
        let sent = transport.sent.lock().await;
        let stop_idx = sent
            .iter()
            .position(|m| m.get("method").and_then(|v| v.as_str()) == Some("thread/realtime/stop"))
            .expect("expected thread/realtime/stop before compaction");
        let compact_idx = sent
            .iter()
            .position(|m| m.get("method").and_then(|v| v.as_str()) == Some("thread/compact/start"))
            .expect("expected thread/compact/start");
        assert!(
            stop_idx < compact_idx,
            "WebRTC must tear down cleanly (stop_idx={stop_idx}) before thread/compact/start (compact_idx={compact_idx})"
        );
    }

    // Server signals compaction complete -> FSM resets token count and re-warms WebRTC
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "method": "thread/compacted",
        "params": { "threadId": tid, "turnId": "turn-compact-1" }
    }));
    transport.emit_completed(&tid, "turn-compact-1", None).await;

    let mut saw_rewarm = false;
    for _ in 0..80 {
        let sent = transport.sent.lock().await;
        if sent
            .iter()
            .any(|m| m.get("method").and_then(|v| v.as_str()) == Some("thread/realtime/start"))
        {
            saw_rewarm = true;
            break;
        }
        drop(sent);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        saw_rewarm,
        "expected WebRTC to re-warm via thread/realtime/start after compaction completes"
    );
    let rec = fsm.voice_thread_record().await.expect("voice_thread_record");
    assert_eq!(rec.compaction_count, 1);
    assert_eq!(rec.last_input_tokens, 0);

    fsm.shutdown_realtime(None).await;
    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_failed_delegation_clears_in_flight_unless_active_turn_set() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;
    use engram_core::dialogue::thread_lifecycle::VoiceThreadAction;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            voice_thread_compact_tokens: 1_000,
            voice_thread_rotate_max_tokens: 50_000,
            voice_thread_maintenance_idle_sec: 10.0,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 60.0,
        ..VoiceConfig::default()
    })
    .await;
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        mode: DialogueMode::Off,
        ..DialogueRuntimeSettings::default()
    })
    .await;
    let tid = fsm.ensure_voice_thread().await.unwrap();

    // Record one prior completed turn so turns_since_compact >= 1 in Part A and Part B.
    transport.emit_completed(&tid, "turn-prior-0", None).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Seed high token count so we can observe maintenance gating cleanly
    transport.push_server_message(json!({
        "jsonrpc": "2.0",
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": tid,
            "turnId": "turn-u",
            "tokenUsage": {
                "last": { "inputTokens": 1500, "cachedInputTokens": 0, "outputTokens": 50, "totalTokens": 1550 },
                "total": { "inputTokens": 1500, "outputTokens": 50 }
            }
        }
    }));
    tokio::time::sleep(Duration::from_millis(20)).await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;

    // Part A: No Codex turn (active_turn_id == None).
    // DelegationStarted blocks idle maintenance; stale/mismatched DelegationFailed must NOT clear it.
    ev_tx
        .send(RealtimeEvent::DelegationStarted {
            step_id: "del-a1".to_string(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    assert_eq!(
        fsm.run_voice_thread_maintenance_now().await,
        VoiceThreadAction::None,
        "maintenance must be blocked while realtime_delegation_in_flight is true"
    );

    ev_tx
        .send(RealtimeEvent::DelegationFailed {
            step_id: "del-stale".to_string(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    assert_eq!(
        fsm.run_voice_thread_maintenance_now().await,
        VoiceThreadAction::None,
        "stale/mismatched step_id must NOT clear active delegation"
    );

    // Matching DelegationFailed clears realtime_delegation_in_flight while preserving
    // realtime_proactive_allowed_until so Realtime's spoken error/apology from Idle can play.
    ev_tx
        .send(RealtimeEvent::DelegationFailed {
            step_id: "del-a1".to_string(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![2u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2200,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Не удалось выполнить запрос.".to_string(),
        ))
        .unwrap();
    for _ in 0..40 {
        if station.announces.lock().await.len() == 1 && fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        station.announces.lock().await.len(),
        1,
        "realtime_proactive_allowed_until must stay preserved on DelegationFailed so spoken error plays"
    );

    // Because realtime_delegation_in_flight was cleared, that single spoken apology consumed
    // realtime_proactive_allowed_until and a subsequent unsolicited audio chunk in Idle is dropped.
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![2u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2200,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(
        station.announces.lock().await.len(),
        1,
        "subsequent spontaneous audio in Idle must be dropped after delegation failure cleared in-flight state"
    );

    // Part B: When active_turn_id IS already set, DelegationFailed must NOT clear realtime_delegation_in_flight.
    // First arm delegation_in_flight while idle, then start a Codex turn so active_turn_id is Some(...).
    ev_tx
        .send(RealtimeEvent::DelegationStarted {
            step_id: "del-b1".to_string(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    fsm.handle_text_message("Проверь задачу", true)
        .await
        .unwrap();
    for _ in 0..40 {
        if fsm.active_turn_id().await.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let active_turn = fsm.active_turn_id().await.expect("expected active_turn_id");

    ev_tx
        .send(RealtimeEvent::DelegationFailed {
            step_id: "del-b1".to_string(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;

    // Complete the active text turn so FSM returns to Idle.
    transport.emit_completed(&tid, &active_turn, None).await;
    for _ in 0..40 {
        if fsm.state() == FsmState::Idle && fsm.active_turn_id().await.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fsm.state(), FsmState::Idle);

    // Because DelegationFailed arrived while active_turn_id was set, realtime_delegation_in_flight
    // remained true and still blocks idle maintenance until cleared.
    assert_eq!(
        fsm.run_voice_thread_maintenance_now().await,
        VoiceThreadAction::None,
        "DelegationFailed must NOT clear realtime_delegation_in_flight when active_turn_id is set"
    );

    // Now that active_turn_id is None, a matching DelegationFailed clears in-flight state,
    // and once the spoken apology consumes the proactive window, maintenance unblocks immediately.
    ev_tx
        .send(RealtimeEvent::DelegationStarted {
            step_id: "del-b2".to_string(),
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::DelegationFailed {
            step_id: "del-b2".to_string(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![3u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2200,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Ошибка делегирования.".to_string(),
        ))
        .unwrap();
    for _ in 0..40 {
        if station.announces.lock().await.len() == 2 && fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(station.announces.lock().await.len(), 2);
    let action = fsm.run_voice_thread_maintenance_now().await;
    assert!(
        matches!(action, VoiceThreadAction::Compact(_)),
        "expected Compact after DelegationFailed cleared in-flight state and apology played, got: {action:?}"
    );

    fsm.shutdown_realtime(None).await;
    codex.stop().await;
}

#[tokio::test]
async fn test_voice_thread_settings_mode_switch_and_legacy_env_var_fallbacks() {
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    // 1. Legacy env var fallback: VOICE_THREAD_FILE & SEMANTIC_MEMORY_CACHE_FILE
    let legacy_env = HashMap::from([
        (
            "VOICE_THREAD_FILE".to_string(),
            "/tmp/legacy_voice_thread.json".to_string(),
        ),
        (
            "SEMANTIC_MEMORY_CACHE_FILE".to_string(),
            "/tmp/legacy_semantic_cache.json".to_string(),
        ),
    ]);
    let legacy_cfg = AppConfig::load_from_map(&legacy_env);
    assert_eq!(
        legacy_cfg.memory.voice_thread_file,
        std::path::PathBuf::from("/tmp/legacy_voice_thread.json")
    );
    assert_eq!(
        legacy_cfg.memory.semantic_cache_file,
        std::path::PathBuf::from("/tmp/legacy_semantic_cache.json")
    );
    assert_eq!(legacy_cfg.codex.reasoning_summary, "concise");

    // Canonical env vars take precedence over legacy names
    let mut both_env = legacy_env.clone();
    both_env.insert(
        "CODEX_VOICE_THREAD_FILE".to_string(),
        "/tmp/canonical_voice_thread.json".to_string(),
    );
    both_env.insert(
        "MEMORY_SEMANTIC_CACHE_FILE".to_string(),
        "/tmp/canonical_semantic_cache.json".to_string(),
    );
    both_env.insert("CODEX_REASONING_SUMMARY".to_string(), "invalid".to_string());
    let both_cfg = AppConfig::load_from_map(&both_env);
    assert_eq!(
        both_cfg.memory.voice_thread_file,
        std::path::PathBuf::from("/tmp/canonical_voice_thread.json")
    );
    assert_eq!(
        both_cfg.memory.semantic_cache_file,
        std::path::PathBuf::from("/tmp/canonical_semantic_cache.json")
    );
    // Invalid CODEX_REASONING_SUMMARY env var is preserved (trimmed/lowercased) so
    // validate_runtime() rejects typos consistently with approval_policy/sandbox_mode.
    assert_eq!(both_cfg.codex.reasoning_summary, "invalid");
    assert!(both_cfg.validate_runtime().is_err());
    both_env.insert("CODEX_REASONING_SUMMARY".to_string(), " DETAILED ".to_string());
    let valid_cfg = AppConfig::load_from_map(&both_env);
    assert_eq!(valid_cfg.codex.reasoning_summary, "detailed");
    assert!(valid_cfg.validate_runtime().is_ok());

    // 2. VoiceThreadSettings tracks pipeline_mode: switching Local -> CodexRealtime
    //    forces ensure_voice_thread to start a fresh thread without local-only directives.
    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Local,
        ..VoiceConfig::default()
    })
    .await;
    let tid_local = fsm.ensure_voice_thread().await.unwrap();
    assert_eq!(tid_local, "thr_1");
    // Same settings -> reuses existing thread
    assert_eq!(fsm.ensure_voice_thread().await.unwrap(), "thr_1");

    // Switching pipeline_mode -> VoiceThreadSettings differs -> starts a new thread
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        ..VoiceConfig::default()
    })
    .await;
    let tid_rt = fsm.ensure_voice_thread().await.unwrap();
    assert_eq!(tid_rt, "thr_2");

    let sent = transport.sent.lock().await;
    let starts: Vec<&Value> = sent
        .iter()
        .filter(|m| m.get("method").and_then(|v| v.as_str()) == Some("thread/start"))
        .collect();
    assert_eq!(starts.len(), 2);
    let local_instr = starts[0]["params"]["developerInstructions"]
        .as_str()
        .unwrap_or("");
    let rt_instr = starts[1]["params"]["developerInstructions"]
        .as_str()
        .unwrap_or("");
    assert!(local_instr.contains("[[D:ASK]]"));
    assert!(local_instr.contains("[[CHOICES:"));
    assert!(!rt_instr.contains("[[D:ASK]]"));
    assert!(rt_instr.contains("[[CHOICES:"));

    drop(sent);
    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_filler_audio_before_delegation_started_marks_filler_turn() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let station = SpyStation::new(Duration::from_millis(80));
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 10.0,
        ..VoiceConfig::default()
    })
    .await;
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        mode: DialogueMode::Continuous,
        follow_up_min_sec: 0.15,
        follow_up_base_sec: 0.15,
        follow_up_ask_bonus_sec: 0.0,
        follow_up_max_sec: 0.20,
        ..DialogueRuntimeSettings::default()
    })
    .await;
    let tid = fsm.ensure_voice_thread().await.unwrap();

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    ev_tx
        .send(RealtimeEvent::UserTranscriptDone(
            "Проверь почту".to_string(),
        ))
        .unwrap();

    // Filler audio starts BEFORE DelegationStarted arrives.
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![2u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2200,
        })
        .unwrap();
    for _ in 0..20 {
        if fsm.state() == FsmState::Speaking {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(fsm.state(), FsmState::Speaking);

    // DelegationStarted arrives mid-filler, then delegation completes before filler ends.
    ev_tx
        .send(RealtimeEvent::DelegationStarted {
            step_id: "del-late-start".to_string(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    transport
        .emit_completed(&tid, "turn_fast_late_start", None)
        .await;
    tokio::time::sleep(Duration::from_millis(10)).await;

    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Сейчас проверю.".to_string(),
        ))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        fsm.state(),
        FsmState::Idle,
        "filler audio arriving before DelegationStarted must still mark realtime_filler_turn and return to Idle"
    );

    fsm.shutdown_realtime(None).await;
    codex.stop().await;
}

#[tokio::test]
async fn test_realtime_delegation_failed_mid_filler_preserves_proactive_error_reply() {
    use engram_core::codex::realtime_webrtc::{RealtimeEvent, WEBRTC_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    let transport = InMemoryMockCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig {
            mock_mode: false,
            ..CodexConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.unwrap();

    let station = SpyStation::new(Duration::from_millis(80));
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&codex),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::CodexRealtime,
        codex_realtime_idle_timeout_sec: 10.0,
        ..VoiceConfig::default()
    })
    .await;
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        mode: DialogueMode::Continuous,
        follow_up_min_sec: 0.15,
        follow_up_base_sec: 0.15,
        follow_up_ask_bonus_sec: 0.0,
        follow_up_max_sec: 0.20,
        ..DialogueRuntimeSettings::default()
    })
    .await;
    let _tid = fsm.ensure_voice_thread().await.unwrap();

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    ev_tx
        .send(RealtimeEvent::UserTranscriptDone(
            "Проверь статус сервера".to_string(),
        ))
        .unwrap();

    // 1. Delegation starts and Realtime begins speaking a filler phrase.
    ev_tx
        .send(RealtimeEvent::DelegationStarted {
            step_id: "del-mid-fail".to_string(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![2u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2200,
        })
        .unwrap();
    for _ in 0..20 {
        if fsm.state() == FsmState::Speaking {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(fsm.state(), FsmState::Speaking);

    // 2. DelegationFailed arrives during filler playback BEFORE AssistantTurnDone.
    ev_tx
        .send(RealtimeEvent::DelegationFailed {
            step_id: "del-mid-fail".to_string(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;

    // 3. Filler finishes: must return to Idle (no premature FollowUp) and keep proactive window open.
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Секунду, сейчас проверю.".to_string(),
        ))
        .unwrap();
    for _ in 0..40 {
        if fsm.state() == FsmState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        fsm.state(),
        FsmState::Idle,
        "filler turn must return to Idle without premature FollowUp when DelegationFailed arrives mid-filler"
    );
    {
        let anns = station.announces.lock().await;
        assert_eq!(anns.len(), 1);
        assert!(
            !anns[0].2,
            "filler announce must keep start_conversation=false"
        );
    }

    // 4. Realtime's spoken error reply from Idle must still play (proactive window preserved).
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_48k: vec![3u8; (WEBRTC_SAMPLE_RATE / 50) as usize * 2],
            peak: 2400,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Не удалось проверить статус сервера.".to_string(),
        ))
        .unwrap();
    for _ in 0..50 {
        if station.announces.lock().await.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        station.announces.lock().await.len(),
        2,
        "proactive spoken error reply must still play after mid-filler DelegationFailed"
    );

    fsm.shutdown_realtime(None).await;
    codex.stop().await;
}
