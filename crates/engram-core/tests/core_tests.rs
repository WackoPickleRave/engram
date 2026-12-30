use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use engram_core::config::{
    render_agent_browser_config, render_opencode_config_json, AppConfig, DialogueConfig,
    MlWorkerConfig, OpenCodeConfig, VoiceConfig,
};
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
use engram_core::opencode::client::{
    ApprovalDecision, OpenCodeApprovalRequest, OpenCodeBackend, OpenCodeClient, OpenCodeServerInfo,
    OpenCodeSseEvent, PromptOptions,
};
use engram_core::opencode::task_manager::BackgroundTaskManager;
use engram_core::skills::{seed_skills_dir, sync_to_opencode_home};
use engram_core::state::StateStore;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex, Notify};

// =========================================================================
// 1. Config Redaction, Validation & Atomic OpenCode Config Rendering
// =========================================================================

#[test]
fn test_config_redaction_validation_and_opencode_json_render() {
    let env: HashMap<String, String> = [
        ("STATION_IP", "192.0.2.55"),
        ("STATION_MAC", "11:22:33:44:55:66"),
        ("STATION_ESPHOME_NOISE_PSK", "super-secret-noise-psk-12345"),
        ("OPENCODE_API_KEY", "sk-dashscope-super-secret-xyz"),
        ("OPENCODE_SERVER_PASSWORD", "opencode-server-secret-pass"),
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
        "sk-dashscope-super-secret-xyz",
        "opencode-server-secret-pass",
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

    // Atomic opencode.json render never leaks raw secrets
    let tmp = tempfile::tempdir().unwrap();
    let opencode_home = tmp.path().join("opencode_home");
    let out = opencode_home.join("opencode.json");
    let rendered = render_opencode_config_json(&cfg_valid.opencode, &out, &env2).unwrap();
    assert!(rendered);
    let content = std::fs::read_to_string(&out).unwrap();
    assert!(!content.contains("sk-dashscope-super-secret-xyz"));
    assert!(!content.contains("opencode-server-secret-pass"));
    assert!(!content.contains("ma-secret-token-999"));
    assert!(!content.contains("admin-secret-token-777"));
    let doc: Value = serde_json::from_str(&content).unwrap();
    assert_eq!(doc["model"], "qwen/qwen3.8-omni-flash");
    assert_eq!(
        doc["providers"]["qwen"]["settings"]["apiKey"],
        "{env:OPENCODE_PROVIDER_API_KEY}"
    );
    assert!(doc["providers"]["qwen"]["models"]["qwen3.8-omni-flash-notools"].is_object());
    assert_eq!(doc["permissions"][0]["effect"], "allow");
    assert_eq!(
        doc["mcp"]["servers"]["engram-media"]["environment"]["ENGRAM_CORE_INTERNAL_URL"],
        "http://127.0.0.1:8099"
    );
    assert!(doc["mcp"]["servers"]["engram-tasks"].is_object());
    assert!(doc["mcp"]["servers"]["engram-memory"].is_object());
    assert!(doc["mcp"]["servers"].get("playwright").is_none());

    // Permission mode & transport validation
    let mut env_ask = env2.clone();
    env_ask.insert("OPENCODE_PERMISSION_MODE".into(), "ask".into());
    let cfg_ask = AppConfig::load_from_map(&env_ask);
    assert!(render_opencode_config_json(&cfg_ask.opencode, &out, &env_ask).unwrap());
    let ask_doc: Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(ask_doc["permissions"][0]["effect"], "ask");

    let mut env_invalid_perm = env2.clone();
    env_invalid_perm.insert("OPENCODE_PERMISSION_MODE".into(), "invalid-mode".into());
    let invalid_cfg = AppConfig::load_from_map(&env_invalid_perm);
    assert!(render_opencode_config_json(&invalid_cfg.opencode, &out, &env_invalid_perm).is_err());
    assert!(invalid_cfg.validate_runtime().is_err());

    let mut env_invalid_transport = env2.clone();
    env_invalid_transport.insert("OPENCODE_TRANSPORT".into(), "stdio".into());
    let invalid_transport_cfg = AppConfig::load_from_map(&env_invalid_transport);
    assert!(
        render_opencode_config_json(&invalid_transport_cfg.opencode, &out, &env_invalid_transport)
            .is_err()
    );
    assert!(invalid_transport_cfg.validate_runtime().is_err());

    // Graceful fallback: AGENT_BROWSER_ENABLED=true without agent-browser in PATH skips config
    let workdir = tmp.path().join("workspace");
    let home_dir = tmp.path().join("home");
    std::fs::create_dir_all(&home_dir).unwrap();
    let mut env_ab = env.clone();
    env_ab.insert("HOME".into(), home_dir.to_string_lossy().into_owned());
    env_ab.insert("AGENT_BROWSER_ENABLED".into(), "true".into());
    env_ab.insert("PATH".into(), tmp.path().to_string_lossy().into_owned());
    assert!(!render_agent_browser_config(&opencode_home, &workdir, &env_ab).unwrap());
    assert!(!opencode_home.join("agent-browser.config.json").exists());
    assert!(!home_dir.join(".agent-browser/config.json").exists());

    // When agent-browser binary exists in PATH, renders <opencode_home>/agent-browser.config.json
    // (and $HOME/.agent-browser/config.json only inside Docker), creates socket dir, and cleans legacy playwright config
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let fake_bin = bin_dir.join("agent-browser");
    std::fs::write(&fake_bin, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&fake_bin).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_bin, perms).unwrap();
    }
    std::fs::create_dir_all(workdir.join(".playwright")).unwrap();
    std::fs::write(workdir.join(".playwright/cli.config.json"), "{}").unwrap();
    env_ab.insert("PATH".into(), bin_dir.to_string_lossy().into_owned());
    env_ab.insert(
        "BROWSER_CDP_ENDPOINT".into(),
        "http://browser-audio-bridge:9222".into(),
    );
    assert!(render_agent_browser_config(&opencode_home, &workdir, &env_ab).unwrap());
    assert!(!workdir.join(".playwright/cli.config.json").exists());
    assert!(opencode_home.join("agent-browser-sockets").is_dir());
    let oc_ab_cfg = opencode_home.join("agent-browser.config.json");
    let home_ab_cfg = home_dir.join(".agent-browser/config.json");
    let in_docker = std::path::Path::new("/.dockerenv").exists();
    let expected_paths: Vec<&std::path::Path> = if in_docker {
        vec![oc_ab_cfg.as_path(), home_ab_cfg.as_path()]
    } else {
        assert!(!home_ab_cfg.exists());
        vec![oc_ab_cfg.as_path()]
    };
    for cfg_path in expected_paths {
        let ab_cfg: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(cfg_path).unwrap()).unwrap();
        assert_eq!(ab_cfg["cdp"], "http://browser-audio-bridge:9222");
        assert_eq!(ab_cfg["idleTimeout"], "10m");
        assert_eq!(ab_cfg["maxSessions"], 8);
        assert_eq!(ab_cfg["noAutoDialog"], true);
    }

    // Disabled via AGENT_BROWSER_ENABLED=false -> returns false and removes stale rendered config
    env_ab.insert("AGENT_BROWSER_ENABLED".into(), "false".into());
    assert!(!render_agent_browser_config(&opencode_home, &workdir, &env_ab).unwrap());
    assert!(!oc_ab_cfg.exists());
    if in_docker {
        assert!(!home_ab_cfg.exists());
    }

    // Skill seeding: auto-upgrades unmodified bundled skills, removes unmodified retired skills,
    // preserves user-customized skills untouched, and mirrors cleanly to OpenCode home.
    let skills_dir = tmp.path().join("skills");
    let v1_seed = tmp.path().join("v1_seed");
    std::fs::create_dir_all(v1_seed.join("playwright-cli")).unwrap();
    std::fs::create_dir_all(v1_seed.join("browser-workflow")).unwrap();
    std::fs::write(v1_seed.join("MAIN.md"), "legacy MAIN").unwrap();
    std::fs::write(
        v1_seed.join("playwright-cli/SKILL.md"),
        "---\nname: playwright-cli\ndescription: legacy\n---\n",
    )
    .unwrap();
    std::fs::write(
        v1_seed.join("browser-workflow/SKILL.md"),
        "---\nname: browser-workflow\ndescription: legacy\n---\n",
    )
    .unwrap();
    seed_skills_dir(&[v1_seed.as_path()], &skills_dir).unwrap();

    // User customizes browser-workflow/SKILL.md; MAIN.md and playwright-cli/SKILL.md stay unmodified
    let user_skill = skills_dir.join("browser-workflow/SKILL.md");
    std::fs::write(&user_skill, "user customized skill content").unwrap();

    let real_skills = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../core/skills");
    let upgrade_report = seed_skills_dir(&[real_skills.as_path()], &skills_dir).unwrap();
    assert!(upgrade_report.upgraded_files.iter().any(|f| f == "MAIN.md"));
    assert!(upgrade_report
        .seeded_files
        .iter()
        .any(|f| f == "agent-browser/SKILL.md"));
    assert!(upgrade_report
        .removed_legacy_files
        .iter()
        .any(|f| f == "playwright-cli/SKILL.md"));
    assert!(!skills_dir.join("playwright-cli/SKILL.md").exists());
    assert!(!skills_dir.join("playwright-cli").exists());
    assert!(std::fs::read_to_string(skills_dir.join("MAIN.md"))
        .unwrap()
        .contains("agent-browser"));
    assert_eq!(
        std::fs::read_to_string(&user_skill).unwrap(),
        "user customized skill content"
    );

    // User-customized legacy playwright-cli/SKILL.md is preserved untouched
    let custom_pw_dir = tmp.path().join("skills_custom_pw");
    seed_skills_dir(&[v1_seed.as_path()], &custom_pw_dir).unwrap();
    std::fs::write(
        custom_pw_dir.join("playwright-cli/SKILL.md"),
        "my custom legacy skill",
    )
    .unwrap();
    let preserve_report = seed_skills_dir(&[real_skills.as_path()], &custom_pw_dir).unwrap();
    assert!(!preserve_report
        .removed_legacy_files
        .iter()
        .any(|f| f == "playwright-cli/SKILL.md"));
    assert_eq!(
        std::fs::read_to_string(custom_pw_dir.join("playwright-cli/SKILL.md")).unwrap(),
        "my custom legacy skill"
    );

    sync_to_opencode_home(&opencode_home, &skills_dir).unwrap();
    assert_eq!(
        std::fs::read_to_string(opencode_home.join("skills/browser-workflow/SKILL.md")).unwrap(),
        "user customized skill content"
    );
    assert!(opencode_home
        .join("skills/agent-browser/SKILL.md")
        .is_file());
}

// =========================================================================
// 2. SentenceChunker & Local Russian Commands
// =========================================================================

#[test]
fn test_sentence_chunker_abbreviations_clauses_and_streaming() {
    let mut c = SentenceChunker::default();
    assert!(c.feed("Привет! ").is_empty());
    assert_eq!(
        c.feed("Погода сегодня в городе просто отличная. "),
        vec!["Привет! Погода сегодня в городе просто отличная."]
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
        assert_eq!(out.len(), 2, "unexpected split for step={step}: {out:?}");
        assert!(out[0].ends_with("так далее,"));
        assert!(out[1].contains("двести пятьдесят целых пять десятых рубля"));
        assert!(out[1].ends_with("вовремя!"));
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
// Shared Mock OpenCode Backend & Realtime WS Helpers
// =========================================================================

struct TestOpenCodeBackend {
    event_tx: Mutex<Option<mpsc::UnboundedSender<OpenCodeSseEvent>>>,
    event_rx: Mutex<Option<mpsc::UnboundedReceiver<OpenCodeSseEvent>>>,
    sent: Mutex<Vec<Value>>,
    permission_replies: Mutex<Vec<Value>>,
    auto_reply: AtomicBool,
    thread_seq: AtomicUsize,
    turn_seq: AtomicUsize,
    start_turn_delay: Mutex<Option<Duration>>,
    fail_start_turn: AtomicBool,
}

impl TestOpenCodeBackend {
    fn new(auto_reply: bool) -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        Arc::new(Self {
            event_tx: Mutex::new(Some(tx)),
            event_rx: Mutex::new(Some(rx)),
            sent: Mutex::new(Vec::new()),
            permission_replies: Mutex::new(Vec::new()),
            auto_reply: AtomicBool::new(auto_reply),
            thread_seq: AtomicUsize::new(0),
            turn_seq: AtomicUsize::new(0),
            start_turn_delay: Mutex::new(None),
            fail_start_turn: AtomicBool::new(false),
        })
    }

    async fn emit_sse(&self, event_name: &str, data: Value) {
        if let Some(tx) = self.event_tx.lock().await.as_ref() {
            let _ = tx.send(OpenCodeSseEvent {
                event: Some(event_name.to_string()),
                id: None,
                data,
            });
        }
    }

    async fn emit_delta(&self, session_id: &str, turn_id: &str, delta: &str) {
        self.emit_sse(
            "message.part.delta",
            json!({
                "type": "message.part.delta",
                "properties": {
                    "sessionID": session_id,
                    "messageID": turn_id,
                    "part": { "id": "part_text", "type": "text" },
                    "delta": delta,
                }
            }),
        )
        .await;
    }

    async fn emit_message_completed(&self, session_id: &str, turn_id: &str, text: &str) {
        self.emit_sse(
            "message.completed",
            json!({
                "type": "message.completed",
                "properties": {
                    "sessionID": session_id,
                    "info": {
                        "id": turn_id,
                        "sessionID": session_id,
                        "role": "assistant",
                        "time": { "completed": 1 }
                    },
                    "parts": [{ "type": "text", "text": text }]
                }
            }),
        )
        .await;
    }

    async fn emit_completed(&self, session_id: &str, turn_id: &str, error: Option<&str>) {
        if let Some(err) = error {
            self.emit_sse(
                "session.error",
                json!({
                    "type": "session.error",
                    "properties": {
                        "sessionID": session_id,
                        "messageID": turn_id,
                        "error": err,
                    }
                }),
            )
            .await;
        } else {
            self.emit_sse(
                "session.idle",
                json!({
                    "type": "session.idle",
                    "properties": {
                        "sessionID": session_id,
                        "messageID": turn_id,
                    }
                }),
            )
            .await;
        }
    }

    async fn emit_token_usage(
        &self,
        session_id: &str,
        turn_id: &str,
        input_tokens: u64,
        output_tokens: u64,
    ) {
        self.emit_sse(
            "message.updated",
            json!({
                "type": "message.updated",
                "properties": {
                    "sessionID": session_id,
                    "info": {
                        "id": turn_id,
                        "sessionID": session_id,
                        "role": "assistant",
                        "tokens": {
                            "input": input_tokens,
                            "output": output_tokens,
                            "total": input_tokens + output_tokens,
                            "cache": { "read": 0 }
                        }
                    }
                }
            }),
        )
        .await;
    }

    async fn emit_compacted(&self, session_id: &str, turn_id: &str) {
        self.emit_sse(
            "session.compacted",
            json!({
                "type": "session.compacted",
                "properties": {
                    "sessionID": session_id,
                    "messageID": turn_id,
                }
            }),
        )
        .await;
    }

    async fn emit_tool_running(
        &self,
        session_id: &str,
        turn_id: &str,
        call_id: &str,
        tool_name: &str,
    ) {
        self.emit_sse(
            "message.part.updated",
            json!({
                "type": "message.part.updated",
                "properties": {
                    "sessionID": session_id,
                    "messageID": turn_id,
                    "part": {
                        "id": call_id,
                        "callID": call_id,
                        "type": "tool",
                        "tool": tool_name,
                        "state": { "status": "running", "input": {} }
                    }
                }
            }),
        )
        .await;
    }

    async fn emit_permission_asked(&self, request_id: &str, session_id: &str, command: &str) {
        self.emit_sse(
            "permission.asked",
            json!({
                "type": "permission.asked",
                "properties": {
                    "id": request_id,
                    "sessionID": session_id,
                    "title": command,
                    "command": command,
                }
            }),
        )
        .await;
    }

    async fn close(&self) {
        self.event_tx.lock().await.take();
    }
}

#[async_trait]
impl OpenCodeBackend for TestOpenCodeBackend {
    async fn start(&self) -> anyhow::Result<OpenCodeServerInfo> {
        Ok(OpenCodeServerInfo {
            version: Some("mock-v2".to_string()),
            directory: None,
            raw: json!({ "server": "mock" }),
        })
    }

    async fn stop(&self) -> anyhow::Result<()> {
        self.event_tx.lock().await.take();
        Ok(())
    }

    async fn info(&self) -> anyhow::Result<OpenCodeServerInfo> {
        Ok(OpenCodeServerInfo {
            version: Some("mock-v2".to_string()),
            directory: None,
            raw: json!({ "server": "mock" }),
        })
    }

    async fn create_session(
        &self,
        title: Option<&str>,
        cwd: Option<&str>,
        system: Option<&str>,
        agent: Option<&str>,
    ) -> anyhow::Result<String> {
        self.sent.lock().await.push(json!({
            "method": "session/create",
            "params": {
                "title": title,
                "cwd": cwd,
                "system": system,
                "agent": agent,
            }
        }));
        let n = self.thread_seq.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(format!("thr_{n}"))
    }

    async fn get_session(&self, session_id: &str) -> anyhow::Result<Value> {
        self.sent.lock().await.push(json!({
            "method": "session/get",
            "params": { "sessionId": session_id }
        }));
        Ok(json!({ "id": session_id }))
    }

    async fn delete_session(&self, session_id: &str) -> anyhow::Result<()> {
        self.sent.lock().await.push(json!({
            "method": "session/delete",
            "params": { "sessionId": session_id }
        }));
        Ok(())
    }

    async fn list_messages(&self, _session_id: &str) -> anyhow::Result<Vec<Value>> {
        Ok(Vec::new())
    }

    async fn prompt(
        &self,
        session_id: &str,
        text: &str,
        opts: PromptOptions,
    ) -> anyhow::Result<String> {
        self.sent.lock().await.push(json!({
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "text": text,
                "delivery": opts.delivery.as_str(),
                "model": opts.model,
                "system": opts.system,
                "reasoningEffort": opts.reasoning_effort,
                "reasoningSummary": opts.reasoning_summary,
            }
        }));
        if let Some(d) = *self.start_turn_delay.lock().await {
            tokio::time::sleep(d).await;
        }
        if self.fail_start_turn.load(Ordering::SeqCst) {
            return Err(anyhow::anyhow!("OpenCode connection lost"));
        }
        let n = self.turn_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let turn_id = format!("trn_{n}");
        if self.auto_reply.load(Ordering::SeqCst) {
            self.emit_delta(session_id, &turn_id, "Привет из OpenCode!")
                .await;
            self.emit_completed(session_id, &turn_id, None).await;
        }
        Ok(turn_id)
    }

    async fn interrupt(&self, session_id: &str) -> anyhow::Result<Value> {
        self.sent.lock().await.push(json!({
            "method": "session/interrupt",
            "params": { "sessionId": session_id }
        }));
        Ok(json!({ "ok": true }))
    }

    async fn compact(&self, session_id: &str) -> anyhow::Result<Value> {
        self.sent.lock().await.push(json!({
            "method": "session/compact",
            "params": { "sessionId": session_id }
        }));
        Ok(json!({ "ok": true }))
    }

    async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        decision: &ApprovalDecision,
    ) -> anyhow::Result<Value> {
        let entry = json!({
            "method": "permission/reply",
            "params": {
                "sessionId": session_id,
                "requestId": request_id,
                "approved": decision.approved,
                "reply": decision.reply_value(),
                "reason": decision.reason,
            }
        });
        self.sent.lock().await.push(entry.clone());
        self.permission_replies.lock().await.push(entry);
        Ok(json!({ "ok": true }))
    }

    async fn reply_form(
        &self,
        session_id: &str,
        request_id: &str,
        answers: &HashMap<String, Vec<String>>,
    ) -> anyhow::Result<Value> {
        self.sent.lock().await.push(json!({
            "method": "form/reply",
            "params": {
                "sessionId": session_id,
                "requestId": request_id,
                "answers": answers,
            }
        }));
        Ok(json!({ "ok": true }))
    }

    async fn list_skills(&self) -> anyhow::Result<Value> {
        Ok(json!({ "skills": [] }))
    }

    async fn subscribe_events(&self) -> anyhow::Result<mpsc::UnboundedReceiver<OpenCodeSseEvent>> {
        if let Some(rx) = self.event_rx.lock().await.take() {
            return Ok(rx);
        }
        let (tx, rx) = mpsc::unbounded_channel();
        *self.event_tx.lock().await = Some(tx);
        Ok(rx)
    }
}

async fn unreachable_ws_url() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    format!("ws://{addr}/realtime")
}

async fn spawn_mock_realtime_ws_server(
    send_session_created: bool,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connects = Arc::new(AtomicUsize::new(0));
    let connects_bg = Arc::clone(&connects);
    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            connects_bg.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                if let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await {
                    if send_session_created {
                        let _ = ws
                            .send(tokio_tungstenite::tungstenite::Message::Text(
                                json!({
                                    "type": "session.created",
                                    "session": { "id": "mock-qwen-ws" }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    }
                    while let Some(Ok(_msg)) = ws.next().await {}
                }
            });
        }
    });
    (format!("ws://{addr}/realtime"), connects, handle)
}

// =========================================================================
// 3. OpenCode Client Lifecycle, Permissions & BackgroundTaskManager
// =========================================================================

#[tokio::test]
async fn test_opencode_client_lifecycle_tool_progress_and_permissions() {
    let transport = TestOpenCodeBackend::new(true);
    let store = StateStore::new(false);
    let cfg = OpenCodeConfig {
        permission_mode: "ask".to_string(),
        approval_timeout_sec: 0.12,
        tool_progress_feedback_sec: 0.05,
        ..Default::default()
    };
    let client = OpenCodeClient::new(cfg, Some(store.clone()), Some(transport.clone()));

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

    let sid = client.create_session("voice", None, None).await.unwrap();
    assert_eq!(sid, "thr_1");
    let turn_id = client
        .send_prompt(&sid, "Скажи привет", PromptOptions::default())
        .await
        .unwrap();
    assert_eq!(turn_id, "trn_1");

    tokio::time::timeout(Duration::from_secs(2), completed.notified())
        .await
        .unwrap();
    assert_eq!(*deltas.lock().await, vec!["Привет из OpenCode!"]);

    // Slow tool progress fires after threshold
    transport
        .emit_tool_running("thr_1", "trn_slow", "call_1", "browser_search")
        .await;
    tokio::time::sleep(Duration::from_millis(90)).await;
    assert_eq!(*progress.lock().await, vec!["Выполняю browser_search"]);

    // Permission accept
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
    transport
        .emit_permission_asked("perm_99", "thr_1", "ls -la")
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        transport.permission_replies.lock().await.last().unwrap()["params"]["reply"],
        "once"
    );

    // Permission timeout -> reject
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
    transport
        .emit_permission_asked("perm_100", "thr_1", "rm -rf /tmp/foo")
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        transport.permission_replies.lock().await.last().unwrap()["params"]["reply"],
        "reject"
    );
    client.stop().await;

    // permission_mode="allow" auto-approves without invoking handler
    let transport_allow = TestOpenCodeBackend::new(false);
    let client_allow = OpenCodeClient::new(
        OpenCodeConfig {
            permission_mode: "allow".to_string(),
            ..Default::default()
        },
        None,
        Some(Arc::clone(&transport_allow) as Arc<dyn OpenCodeBackend>),
    );
    client_allow.start().await.unwrap();
    let handler_calls = Arc::new(AtomicUsize::new(0));
    let hc = Arc::clone(&handler_calls);
    client_allow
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
    transport_allow
        .emit_permission_asked("perm_auto_1", "thr_1", "cat /app/SKILL.md")
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(handler_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        transport_allow
            .permission_replies
            .lock()
            .await
            .last()
            .unwrap()["params"]["reply"],
        "once"
    );
    client_allow.stop().await;
}

#[tokio::test]
async fn test_background_task_manager_and_gentle_notifications() {
    let transport = TestOpenCodeBackend::new(false);
    let store = StateStore::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(opencode.start().await.unwrap());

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
        Arc::clone(&opencode),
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

    opencode.stop().await;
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
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(opencode.start().await.unwrap());

    let ml = FakeMl::new(
        vec![
            VadDecision {
                state: VadState::SpeechEnded,
                speech_prob: 0.1,
                should_finalize: true,
                reason: "silence_end".into(),
            },
            // Trailing non-speech packet arriving during early-Thinking grace window.
            VadDecision {
                state: VadState::WaitingSpeech,
                speech_prob: 0.05,
                should_finalize: false,
                reason: String::new(),
            },
        ],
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
        opencode.clone(),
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
        opencode.clone(),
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_fsm_barge_in_and_approvals() {
    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(opencode.start().await.unwrap());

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
        opencode.clone(),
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

    // Barge-in aborts HTTP clip, interrupts OpenCode, preserves voice_thread_id
    fsm.handle_wake_or_start(true).await;
    assert_eq!(fsm.state(), FsmState::Listening);
    assert_eq!(publisher.aborted.lock().await.len(), 1);
    assert_eq!(fsm.voice_thread_id().await.as_deref(), Some("thr_1"));
    assert!(transport
        .sent
        .lock()
        .await
        .iter()
        .any(|m| m.get("method").and_then(|v| v.as_str()) == Some("session/interrupt")));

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
        opencode.clone(),
        fast_station,
        publisher.clone(),
        None,
        None,
        None,
        false,
    )
    .await;

    let req = OpenCodeApprovalRequest {
        request_id: "1".into(),
        session_id: "thr_1".into(),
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
    let req2 = OpenCodeApprovalRequest {
        request_id: "2".into(),
        session_id: "thr_1".into(),
        turn_id: Some("t2".into()),
        command: "перезагрузить хост".into(),
        reason: String::new(),
        raw_params: json!({}),
    };
    let dec2 = fsm_appr.handle_approval_request(req2).await;
    assert!(!dec2.approved);
    assert_eq!(dec2.reason, "timeout");

    opencode.stop().await;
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
        ("OPENCODE_API_KEY", "sk-secret-opencode-key-should-not-leak"),
        ("OPENCODE_SERVER_PASSWORD", "secret-opencode-pass"),
        ("MUSIC_ASSISTANT_TOKEN", "secret-ma-token-should-not-leak"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();

    let cfg = AppConfig::load_from_map(&env);
    let store = StateStore::new(false);
    let server = EngramHttpServer::new(cfg, store.clone());
    server.start().await.unwrap();

    let tts_base = format!("http://127.0.0.1:{}", server.tts_bound_port());
    let admin_base = format!("http://127.0.0.1:{}", server.admin_bound_port());
    let client = reqwest::Client::new();

    // 1. Strict port isolation: TTS port returns 200 on /healthz and 404 on ALL admin/dashboard routes
    let r = client.get(format!("{tts_base}/healthz")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    for blocked in [
        "/",
        "/readyz",
        "/api/status",
        "/api/tasks",
        "/internal/tasks",
        "/api/opencode/status",
    ] {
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
    store.set_opencode_state(true, true, "ready", "Alibaba Cloud Model Studio");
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
    assert!(html.contains("ENGRAM"));

    let raw_status = client.get(format!("{admin_base}/api/status")).send().await.unwrap().text().await.unwrap();
    for secret in [
        "secret-psk-should-not-leak",
        "sk-secret-opencode-key-should-not-leak",
        "secret-opencode-pass",
        "secret-ma-token-should-not-leak",
        "operator-secret-token",
        "192.0.2.99",
    ] {
        assert!(!raw_status.contains(secret), "secret leaked: {secret}");
    }
    let status_json: Value = serde_json::from_str(&raw_status).unwrap();
    assert_eq!(status_json["admin_auth_required"], true);
    assert_eq!(status_json["opencode"]["connected"], true);
    assert_eq!(status_json["opencode"]["provider"], "qwen");
    assert_eq!(status_json["opencode"]["working_model"], "qwen3.8-omni-flash");
    assert_eq!(
        status_json["opencode"]["realtime_model"],
        "qwen3.8-omni-flash-realtime"
    );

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
    assert!(demo_json["dialogue"]["transcript"].as_array().unwrap().len() >= 6);

    // 4. Bearer auth enforcement + concurrent approve/deny (200 + 409)
    let (rec, rx) = store.create_approval("перезапустить сервис", "opencode", 15.0, None);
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

    // 5. OpenCode status endpoint requires Bearer auth and exposes model metadata
    let r_oc_unauth = client
        .get(format!("{admin_base}/api/opencode/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(r_oc_unauth.status(), 401);

    let r_oc = client
        .get(format!("{admin_base}/api/opencode/status"))
        .bearer_auth("operator-secret-token")
        .send()
        .await
        .unwrap();
    assert_eq!(r_oc.status(), 200);
    let oc_json: Value = r_oc.json().await.unwrap();
    assert_eq!(oc_json["provider"], "qwen");
    assert_eq!(oc_json["working_model"], "qwen3.8-omni-flash");
    assert_eq!(oc_json["realtime_model"], "qwen3.8-omni-flash-realtime");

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

    server.stop().await;
}

// =========================================================================
// 6. Audit Verification Tests (P1/P2 critical logic)
// =========================================================================

#[tokio::test]
async fn test_fsm_handle_stop_and_unrecognized_empty_stt_in_awaiting_approval() {
    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(transport),
    );
    assert!(opencode.start().await.unwrap());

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
        opencode.clone(),
        station,
        publisher,
        None,
        None,
        None,
        true,
    )
    .await;

    let req = OpenCodeApprovalRequest {
        request_id: "42".into(),
        session_id: "thr_1".into(),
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_opencode_disconnect_unblocks_fsm_resets_ducking_and_fails_tasks() {
    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(opencode.start().await.unwrap());

    let ml = FakeMl::new(vec![], "Расскажи новости");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let duck_events = Arc::new(Mutex::new(Vec::<bool>::new()));
    let duck_ref = Arc::clone(&duck_events);

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        ml.clone(),
        opencode.clone(),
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

    let task_mgr = BackgroundTaskManager::new(opencode.clone(), store.clone(), None).await;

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

    // Simulate unexpected OpenCode SSE stream EOF
    transport.close().await;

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
    assert!(!opencode.is_connected());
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
        ("18:30", "восемнадцать часов тридцать минут"),
        ("09:05", "девять часов пять минут"),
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
        ("1000", "тысяча"),
        ("2000000", "два миллиона"),
        ("Wi-Fi и Docker на Home Assistant", "Wi-Fi и Docker на Home Assistant"),
        ("API, USB, HTTP и HTTPS", "API, USB, HTTP и HTTPS"),
        ("A, B, C, x и y", "A, B, C, x и y"),
        ("GPT-4 и v2 в 3D", "GPT-четыре и v два в три D"),
        ("128 GB и 50$", "сто двадцать восемь GB и пятьдесят долларов"),
        ("100% на 10+5", "сто процентов на десять плюс пять"),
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
        // Temperatures
        ("20℃", "двадцать градусов Цельсия"),
        ("72℉", "семьдесят два градуса Фаренгейта"),
        ("30° с лишним", "тридцать градусов с лишним"),
        ("45° from north", "сорок пять градусов from north"),
        ("-5…+7 °C", "минус пять… плюс семь градусов Цельсия"),
        ("±2 °C", "плюс-минус два градуса Цельсия"),
        // Alphanumeric, hyphens & underscores
        (
            "MP3, ARM64, 5G, 1080p, H2O, CO2, 4K",
            "MP три, ARM шестьдесят четыре, пять G, тысяча восемьдесят p, H два O, CO два, четыре K",
        ),
        ("2ГИС, 1С, А4 и М11", "два ГИС, один С, А четыре и М одиннадцать"),
        ("GPT-4, UTF-8, Wi-Fi 6", "GPT-четыре, UTF-восемь, Wi-Fi шесть"),
        (
            "x86_64 и aarch64",
            "x восемьдесят шесть шестьдесят четыре и aarch шестьдесят четыре",
        ),
        ("snake_case, a_b_c и v_1_2", "snake case, a b c и v один два"),
        ("don't и it's", "don't и it's"),
        // Versions / IPs vs decimals / dates
        (
            "v1.2.3 и 0.369.1",
            "v один точка два точка три и ноль точка триста шестьдесят девять точка один",
        ),
        (
            "IP 192.168.1.42",
            "IP сто девяносто два точка сто шестьдесят восемь точка один точка сорок два",
        ),
        (
            "v2.0, Python 3.12 и Qwen 3.8",
            "v два точка ноль, Python три точка двенадцать и Qwen три точка восемь",
        ),
        ("3.14 и 1,05", "три целых четырнадцать сотых и одна целая пять сотых"),
        // Math & symbols
        ("10 - 5 = 5", "десять минус пять равно пять"),
        (
            "2*3=6 и 10 ÷ 2 = 5",
            "два умножить на три равно шесть и десять разделить на два равно пять",
        ),
        (
            "1920×1080 и 10 × 5 = 50",
            "тысяча девятьсот двадцать на тысяча восемьдесят и десять умножить на пять равно пятьдесят",
        ),
        ("C++ и C#", "C плюс плюс и C шарп"),
        ("18+ и ~5 мин", "восемнадцать плюс и примерно пять минут"),
        (
            "> 50% и < 12 мс",
            "больше пятидесяти процентов и меньше двенадцати миллисекунд",
        ),
        (
            "AT&T, 24/7, 1/2, km/h, foo/bar",
            "AT and T, двадцать четыре на семь, один дробь два, km h, foo bar",
        ),
        (
            "задача №5, PR #42, § 3",
            "задача номер пять, PR номер сорок два, параграф три",
        ),
        ("info@engram.lan", "info собака engram.lan"),
        (
            "£50, $10.00 и 0,5‰",
            "пятьдесят фунтов, десять долларов и ноль целых пять десятых промилле",
        ),
        // Russian abbreviations & units
        ("В 2026 г. Москва", "В две тысячи двадцать шестом году Москва"),
        ("200 г. Муку просейте.", "двести граммов. Муку просейте."),
        ("(500 руб.) и (2 сек.)", "(пятьсот рублей) и (две секунды)"),
        (
            "50 м² и 100 МБ/с",
            "пятьдесят квадратных метров и сто мегабайт в секунду",
        ),
        ("10m, 5kg, 100ms, 200px", "десять m, пять kg, сто ms, двести px"),
        // Markdown vs math/symbols & standalone signs
        ("### Заголовок", "Заголовок"),
        ("*bold* и **strong** и ~~strike~~", "bold и strong и strike"),
        ("5г и 10-5 и a+b", "пять граммов и десять-пять и a плюс b"),
        ("-5 и −5", "минус пять и минус пять"),
        (">= 50% и <= 10", "больше или равно пятидесяти процентов и меньше или равно десяти"),
        ("e.g. Docker, i.e. Linux", "e.g. Docker, i.e. Linux"),
        ("first_last@example.com", "first last собака example.com"),
        // Spaceless comparisons before units, currencies, %, temperatures, and signs
        (">50%", "больше пятидесяти процентов"),
        ("<12 мс", "меньше двенадцати миллисекунд"),
        ("<100 руб.", "меньше ста рублей"),
        (">$10", "больше десяти долларов"),
        ("<$10", "меньше десяти долларов"),
        (">20 °C", "больше двадцати градусов Цельсия"),
        ("<=50%", "меньше или равно пятидесяти процентов"),
        (">=100 руб.", "больше или равно ста рублей"),
        (">-5 °C", "больше минус пяти градусов Цельсия"),
        (">+10%", "больше плюс десяти процентов"),
        // Line-leading `>` before signed numbers & nested blockquotes
        (">> Цитата", "Цитата"),
        ("> Цитата", "Цитата"),
        ("> -5 °C", "больше минус пяти градусов Цельсия"),
        ("> +10%", "больше плюс десяти процентов"),
        // Exponentiation, chained `&` and `-`, IP:port
        ("2**3", "два в степени три"),
        ("A & B & C", "A and B and C"),
        ("10 - 5 - 2 = 3", "десять минус пять минус два равно три"),
        (
            "192.168.1.1:22",
            "сто девяносто два точка сто шестьдесят восемь точка один точка один: двадцать два",
        ),
        ("в 18:30", "в восемнадцать часов тридцать минут"),
        // Case-sensitivity & pre-check guard fixes
        ("500 РУБ.", "пятьсот рублей"),
        ("760 мм рт ст", "семьсот шестьдесят миллиметров ртутного столба"),
        ("2026 Г.", "две тысячи двадцать шестого года"),
        ("Www.example.com", ""),
        // Overflow > u64::MAX falls back to digit-by-digit instead of "ноль"
        (
            "$123456789012345678901",
            "один два три четыре пять шесть семь восемь девять ноль один два три четыре пять шесть семь восемь девять ноль один долларов",
        ),
        // Abbreviation period after `ч.`
        ("2 ч. назад", "два часа назад"),
        ("Прошло 2 ч. Потом ушли.", "Прошло два часа. Потом ушли."),
        // Fenced code blocks and Markdown pipe tables stripped; inline code & single-`|` prose intact
        (
            "Вот пример:\n```rust\nfn main() { println!(\"hello\"); }\n```\nГотово.",
            "Вот пример: Готово.",
        ),
        ("```cargo test``` работает.\n", "работает."),
        (
            "Сводка:\n| Параметр | Значение |\n|---|---|\n| Порт | 8099 |\nВсё работает.",
            "Сводка: Всё работает.",
        ),
        (
            "Запусти `cargo test` для проверки A | B.",
            "Запусти cargo test для проверки A B.",
        ),
        ("```python\nprint(123)\n```", ""),
        ("| A | B |\n|---|---|\n| 1 | 2 |", ""),
        // Tier 1B review fixes: boundary guards, signed currencies/units, area/volume, cases, compact phones
        ("MP3 320 Кбит/с", "MP три триста двадцать килобит в секунду"),
        ("X5 ГБ", "X пять гигабайт"),
        ("2.5 м²", "две целых пять десятых квадратного метра"),
        ("< -$10", "меньше минус десяти долларов"),
        ("планы на 2026 г.", "планы на две тысячи двадцать шестой год"),
        ("в 2026-м г. Москва", "в две тысячи двадцать шестом году Москва"),
        ("сегодня 22 декабря", "сегодня двадцать второе декабря"),
        (
            "+79991234567",
            "плюс семь, девятьсот девяносто девять, сто двадцать три, сорок пять, шестьдесят семь",
        ),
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
        !normalized.chars().any(|c| c.is_ascii_digit()),
        "raw ASCII digit leaked into TTS text: {normalized}"
    );
    assert!(normalized.contains("Weather Underground"));
    assert!(normalized.contains("ENGRAM на Linux (Docker, Wi-Fi, v четыре)"));
    assert!(normalized.contains("около плюс семи градусов Цельсия"));
    assert!(normalized.contains("восемь километров в час"));
    assert!(normalized.contains("второго декабря"));
    assert!(normalized.contains("до плюс одиннадцати градусов Цельсия"));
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

#[test]
fn test_tts_golden_corpus() {
    #[derive(serde::Deserialize)]
    struct GoldenCase {
        domain: String,
        input: String,
        expected: String,
        #[serde(default)]
        preserve_latin: Vec<String>,
    }

    let raw = include_str!("fixtures/tts_golden_ru_en.jsonl");
    let mut domains = std::collections::HashSet::new();
    let mut count = 0usize;

    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let case: GoldenCase = serde_json::from_str(trimmed)
            .unwrap_or_else(|e| panic!("invalid JSONL on line {}: {e}", idx + 1));
        domains.insert(case.domain.clone());
        count += 1;

        let got = normalize_for_tts(&case.input);
        assert_eq!(
            got,
            case.expected,
            "golden mismatch [line {}, domain={}] input={:?}",
            idx + 1,
            case.domain,
            case.input
        );
        assert!(
            !got.chars().any(|c| c.is_ascii_digit()),
            "ASCII digit leaked [line {}, domain={}]: {:?}",
            idx + 1,
            case.domain,
            got
        );
        assert!(
            !got.contains("http://") && !got.contains("https://") && !got.to_ascii_lowercase().contains("www."),
            "URL leaked [line {}, domain={}]: {:?}",
            idx + 1,
            case.domain,
            got
        );
        assert!(
            !got.contains("```"),
            "code fence leaked [line {}, domain={}]: {:?}",
            idx + 1,
            case.domain,
            got
        );
        assert!(
            !got.lines().any(|l| {
                let t = l.trim();
                t.starts_with('|') && t[1..].contains('|')
            }),
            "pipe table leaked [line {}, domain={}]: {:?}",
            idx + 1,
            case.domain,
            got
        );
        for token in &case.preserve_latin {
            assert!(
                got.contains(token),
                "Latin token {:?} not preserved [line {}, domain={}]: got={:?}",
                token,
                idx + 1,
                case.domain,
                got
            );
        }
    }

    assert!(count >= 80, "expected >= 80 golden cases, got {count}");
    assert_eq!(domains.len(), 8, "expected 8 domains, got {:?}", domains);
}

#[tokio::test]
async fn test_fsm_item_completed_flushes_and_normalizes_tts_only() {
    let ml = FakeMl::new(vec![], "погода в нью-йорке");
    let station = SpyStation::new(Duration::from_millis(120));
    let publisher = SpyPublisher::new();
    let store = StateStore::new(false);

    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn MlBackend>,
        Arc::clone(&opencode),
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
                .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("session/prompt"));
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
        transport_task
            .emit_message_completed(tid, turn_id, "Проверю погоду в Нью-Йорке.")
            .await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        transport_task.emit_delta(tid, turn_id, "Сейчас +7 °C.").await;
        transport_task
            .emit_message_completed(tid, turn_id, "Сейчас +7 °C.")
            .await;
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

    opencode.stop().await;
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

    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn MlBackend>,
        Arc::clone(&opencode),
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
                .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("session/prompt"));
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_fsm_eager_voice_thread_warmup_and_singleflight() {
    // 1. Mock mode / unauthenticated: warmup is a clean no-op
    let ml = FakeMl::new(vec![], "тест");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let store = StateStore::new(false);
    let opencode_mock = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: true,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        None,
    );
    opencode_mock.start().await.unwrap();
    let fsm_mock = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn MlBackend>,
        Arc::clone(&opencode_mock),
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
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        StateStore::new(false),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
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

    opencode.stop().await;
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
async fn test_realtime_fallback_and_mode_toggle() {
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use engram_core::ml_client::{VadDecision, VadState};

    assert_eq!(VoicePipelineMode::from_env_str("local"), VoicePipelineMode::Local);
    assert_eq!(
        VoicePipelineMode::from_env_str("realtime"),
        VoicePipelineMode::Realtime
    );
    assert_eq!(
        VoicePipelineMode::from_env_str("codex_realtime"),
        VoicePipelineMode::Realtime
    );

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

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
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    let dead_ws = unreachable_ws_url().await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_ws_url: dead_ws,
        realtime_fallback_local: true,
        ..VoiceConfig::default()
    })
    .await;

    let snap_before = store.snapshot(None, None, false);
    assert_eq!(snap_before["voice"]["pipeline_mode"], "realtime");

    // Connecting to unreachable local WS port fails fast -> triggers local fallback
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

    // Simulate fallback status then switch back to OpenCodeRealtime: fallback & reason must reset
    store.update_voice(|v| {
        v.realtime_status = "fallback".to_string();
        v.realtime_last_fallback_reason = Some("stale fallback".to_string());
    });
    fsm.set_pipeline_mode(VoicePipelineMode::Realtime).await;
    let snap_rt = store.snapshot(None, None, false);
    assert_eq!(snap_rt["voice"]["pipeline_mode"], "realtime");
    assert_eq!(snap_rt["voice"]["realtime_status"], "inactive");
    assert!(snap_rt["voice"]["realtime_last_fallback_reason"].is_null());

    fsm.set_pipeline_mode(VoicePipelineMode::Local).await;

    fsm.handle_wake_or_start(true).await;
    assert_eq!(fsm.state(), FsmState::Listening);
    fsm.handle_stop(true).await;
    assert_eq!(fsm.state(), FsmState::Idle);

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_full_lifecycle_and_dedup() {
    use engram_core::opencode::realtime_ws::{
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
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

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
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.set_dialogue_settings(engram_core::config::DialogueRuntimeSettings {
        mode: engram_core::dialogue::policy::DialogueMode::QuestionOnly,
        follow_up_min_sec: 0.06,
        follow_up_base_sec: 0.06,
        follow_up_ask_bonus_sec: 0.0,
        follow_up_max_sec: 0.06,
        ..Default::default()
    })
    .await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_idle_timeout_sec: 0.08,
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
            pcm16_24k: vec![0u8; 960],
            peak: 5,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(fsm.state(), FsmState::Listening);

    // First non-silence chunk transitions to Speaking and creates 24kHz stream clip
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_24k: vec![1u8; 960],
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_midturn_error_buffered_fallback() {
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let ml = FakeMl::new(vec![], "включи свет");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.set_dialogue_settings(engram_core::config::DialogueRuntimeSettings {
        mode: engram_core::dialogue::policy::DialogueMode::Off,
        ..Default::default()
    })
    .await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_fallback_local: true,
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_local_command_interception() {
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let local_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
    let local_cmds_c = Arc::clone(&local_cmds);
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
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
        pipeline_mode: VoicePipelineMode::Realtime,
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_abort_and_idle_teardown() {
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_idle_timeout_sec: 0.04,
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_admin_http_voice_mode_toggle() {
    use engram_core::config::SecretString;
    let mut cfg = AppConfig::default();
    cfg.server.port = 0;
    cfg.server.admin_port = 0;
    cfg.server.admin_token = SecretString::secret("test-admin-token");
    cfg.opencode.mock_mode = true;
    cfg.voice.realtime_api_key = SecretString::secret("test-alibaba-key");

    let store = StateStore::new(false);
    let opencode = OpenCodeClient::new(cfg.opencode.clone(), Some(store.clone()), None);
    opencode.start().await.unwrap();
    let fsm = DialogueFsm::new(
        cfg.dialogue.clone(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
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

    // Valid switch to realtime (canonical)
    let r = client
        .post(format!("{admin_base}/api/voice/mode"))
        .bearer_auth("test-admin-token")
        .json(&json!({ "mode": "realtime" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["voice"]["pipeline_mode"], "realtime");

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

    // Legacy alias "codex_realtime" maps cleanly to canonical "realtime"
    let r = client
        .post(format!("{admin_base}/api/voice/mode"))
        .bearer_auth("test-admin-token")
        .json(&json!({ "mode": "codex_realtime" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["voice"]["pipeline_mode"], "realtime");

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
        .json(&json!({ "mode": "realtime" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);

    server.stop().await;
    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_no_speech_and_post_stop_watchdog() {
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let ml = FakeMl::new(vec![], "привет из фолбэка");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        vad_no_speech_timeout_sec: 0.06,
        realtime_idle_timeout_sec: 0.05,
        realtime_fallback_local: true,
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
        pipeline_mode: VoicePipelineMode::Realtime,
        vad_no_speech_timeout_sec: 0.06,
        realtime_idle_timeout_sec: 0.05,
        realtime_fallback_local: false,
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_status_connecting_until_connected_and_error_fallback_dedup() {
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let ml = FakeMl::new(vec![], "тест фолбэка");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        vad_no_speech_timeout_sec: 0.08,
        realtime_idle_timeout_sec: 0.05,
        realtime_fallback_local: true,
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_followup_cancellation_and_idle_reset() {
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig {
            follow_up_timeout_sec: 0.08,
            ..DialogueConfig::default()
        },
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        ..VoiceConfig::default()
    })
    .await;

    // 1. User speaks during FollowUp -> followup_task is cancelled, utterance continues past 0.08s
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_24k: vec![1u8; 960],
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
            pcm16_24k: vec![1u8; 960],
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
            pcm16_24k: vec![1u8; 960],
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_midstream_error_after_audio_started() {
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let station = SpyStation::new(Duration::from_millis(80));
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig {
            follow_up_timeout_sec: 0.5,
            ..DialogueConfig::default()
        },
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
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
            pcm16_24k: vec![1u8; 960],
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_proactive_delegated_reply_and_idle_deferral() {
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let station = SpyStation::new(Duration::from_millis(30));
    let publisher = SpyPublisher::new();
    let duck_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let duck_events_cb = Arc::clone(&duck_events);

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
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

    fsm.set_dialogue_settings(engram_core::config::DialogueRuntimeSettings {
        mode: engram_core::dialogue::policy::DialogueMode::Off,
        ..Default::default()
    })
    .await;
    let dead_ws = unreachable_ws_url().await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_ws_url: dead_ws,
        realtime_idle_timeout_sec: 0.06,
        realtime_fallback_local: false,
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
            pcm16_24k: vec![1u8; 960],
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

    // 3. Delegation completes, then proactive/deferred response arrives while FSM is Idle
    transport.emit_completed("thr_1", "turn_bg", None).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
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
            pcm16_24k: vec![2u8; 960],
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

    // 4. Now that delegation completed and proactive window was consumed, idle teardown closes session
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        store.snapshot(None, None, false)["voice"]["realtime_status"],
        "inactive"
    );

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_isolates_on_opencode_callbacks() {
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    let dead_ws = unreachable_ws_url().await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_ws_url: dead_ws,
        realtime_fallback_local: false,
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

    // Simulate background OpenCode thread activity on the same voice_thread_id ("thr_1")
    transport.emit_delta("thr_1", "turn_bg", "LEAKED_DELTA ").await;
    transport
        .emit_message_completed("thr_1", "turn_bg", "LEAKED_AGENT_MSG")
        .await;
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
            pcm16_24k: vec![1u8; 960],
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_ambient_noise_false_wake_while_not_connected_returns_idle() {
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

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
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        vad_no_speech_timeout_sec: 0.06,
        realtime_idle_timeout_sec: 0.05,
        realtime_fallback_local: true,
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_connected_speech_silent_realtime_without_stop_fallback() {
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let ml = FakeMl::new(vec![], "фолбэк без stop");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        vad_no_speech_timeout_sec: 0.06,
        realtime_idle_timeout_sec: 0.05,
        realtime_fallback_local: true,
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
        pipeline_mode: VoicePipelineMode::Realtime,
        vad_no_speech_timeout_sec: 0.06,
        realtime_idle_timeout_sec: 0.05,
        realtime_fallback_local: false,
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_watchdog_silero_vad_confirms_quiet_speech_fallback() {
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use engram_core::ml_client::VadDecision;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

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
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        vad_no_speech_timeout_sec: 0.06,
        realtime_idle_timeout_sec: 0.05,
        realtime_fallback_local: true,
        realtime_input_gain: 3.0,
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_watchdog_silero_vad_rejects_quiet_noise_returns_idle() {
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use engram_core::ml_client::VadDecision;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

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
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        vad_no_speech_timeout_sec: 0.06,
        realtime_idle_timeout_sec: 0.05,
        realtime_fallback_local: true,
        realtime_input_gain: 3.0,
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_live_thinking_streaming_and_abort_clear() {
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use engram_core::state::{ThinkingStepKind, ThinkingStepStatus};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();
    let ml = FakeMl::new(vec![], "unused");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_idle_timeout_sec: 10.0,
        realtime_fallback_local: false,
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_local_pause_after_audio_chunk_and_fallback_in_turn_done() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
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
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();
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
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        Some(on_local_cmd),
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_idle_timeout_sec: 1.0,
        ..VoiceConfig::default()
    })
    .await;

    // Case 1: AssistantAudioChunk arrives BEFORE UserTranscriptDone("Поставь на паузу")
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;

    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(opencode.start().await.unwrap());

    let ml = FakeMl::new(vec![], "Расскажи про квантовые компьютеры");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        ml.clone(),
        opencode.clone(),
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
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(opencode.start().await.unwrap());

    let ml = FakeMl::new(vec![], "привет");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        ml.clone(),
        opencode.clone(),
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
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(opencode.start().await.unwrap());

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
        opencode.clone(),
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
        .filter(|m| m.get("method").and_then(|v| v.as_str()) == Some("session/prompt"))
        .count();
    let spoken_before = ml.spoken.lock().await.len();

    // 1st filler in FollowUp -> silently ignored, stays in FollowUp AND re-opens mic via silent WAV
    fsm.handle_audio_frame(&vec![100u8; 1024]).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fsm.state(), FsmState::FollowUp);
    let anns_after_retry = station.announces.lock().await.clone();
    assert_eq!(anns_after_retry.len(), 2);
    assert!(anns_after_retry[1].2);

    // 2nd filler in FollowUp -> silently closes to Idle without OpenCode or error TTS
    fsm.handle_audio_frame(&vec![100u8; 1024]).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(station.run_ends.load(Ordering::SeqCst) >= 1);

    let turn_starts_after = transport
        .sent
        .lock()
        .await
        .iter()
        .filter(|m| m.get("method").and_then(|v| v.as_str()) == Some("session/prompt"))
        .count();
    assert_eq!(turn_starts_after, turn_starts_before);
    assert_eq!(ml.spoken.lock().await.len(), spoken_before);
}

#[tokio::test]
async fn test_continuous_dialogue_realtime_transcript_preservation() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use tokio::sync::mpsc;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(opencode.start().await.unwrap());

    let station = SpyStation::new(Duration::from_millis(80));
    let publisher = SpyPublisher::new();
    let ml = FakeMl::new(vec![], "");

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        ml.clone(),
        opencode.clone(),
        station.clone(),
        publisher.clone(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_idle_timeout_sec: 1.0,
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
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(opencode.start().await.unwrap());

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
        opencode.clone(),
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
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(opencode.start().await.unwrap());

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
        opencode.clone(),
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
async fn test_continuous_dialogue_realtime_tier2_retry_rearms_followup_timer() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use tokio::sync::mpsc;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(transport.clone()),
    );
    assert!(opencode.start().await.unwrap());

    let station = SpyStation::new(Duration::from_millis(30));
    let publisher = SpyPublisher::new();
    let ml = FakeMl::new(vec![], "");

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        ml.clone(),
        opencode.clone(),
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
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_idle_timeout_sec: 1.0,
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
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_idle_timeout_sec: 10.0,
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_nonblocking_wake_and_stop_during_connect() {
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let ml = FakeMl::new(vec![], "");
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&opencode),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    let (ws_url, _ws_connects, ws_handle) = spawn_mock_realtime_ws_server(false).await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_ws_url: ws_url,
        realtime_fallback_local: true,
        ..VoiceConfig::default()
    })
    .await;

    // handle_wake_or_start must return immediately without awaiting WS session.created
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

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 0);

    ws_handle.abort();
    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_nonfatal_error_keeps_session_fatal_closes() {
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let ml = FakeMl::new(vec![], "");
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&opencode),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_fallback_local: false,
        realtime_idle_timeout_sec: 10.0,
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_barge_in_preserves_session() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        SpyStation::new(Duration::from_millis(200)),
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;

    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_watchdog_vad_unconfirmed_keeps_session_no_fallback() {
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use engram_core::ml_client::{VadDecision, VadState};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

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
        Arc::clone(&opencode),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_fallback_local: true,
        vad_no_speech_timeout_sec: 0.05,
        realtime_idle_timeout_sec: 10.0,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;

    // Noisy audio with raw_peak=300 (boosted_peak=900 >= 500) that previously triggered false fallback
    let mut noisy_pcm = vec![0u8; 3200];
    for chunk in noisy_pcm.as_chunks_mut::<2>().0 {
        *chunk = 300i16.to_le_bytes();
    }
    fsm.begin_realtime_turn_for_test(&noisy_pcm).await;
    fsm.handle_stop(false).await; // arms watchdog with from_stop=true

    tokio::time::sleep(Duration::from_millis(140)).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert_eq!(ml.stt_calls.load(Ordering::SeqCst), 0, "Must not run local STT fallback on noise");
    assert!(!ev_tx.is_closed(), "Watchdog with vad_confirmed=false must keep realtime session alive");

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_local_command_fast_path_no_delegation_no_dup() {
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let local_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
    let local_cmds_cb = Arc::clone(&local_cmds);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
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
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_idle_timeout_sec: 10.0,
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
    // race to invoke OpenCode MCP or deliver a late AssistantTurnDone.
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
        .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("session/prompt"));
    assert!(!has_turn_start, "Local command must not delegate via turn/start");

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_barge_in_ignores_response_cancel_not_active_race() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        SpyStation::new(Duration::from_millis(200)),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;

    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_barge_in_suppresses_trailing_audio_until_user_transcript() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let station = SpyStation::new(Duration::from_millis(200));
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn engram_core::dialogue::fsm::StationBridge>,
        Arc::clone(&publisher) as Arc<dyn engram_core::dialogue::fsm::AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    fsm.begin_realtime_turn_for_test(&[]).await;

    // Old response starts Speaking
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
            pcm16_24k: vec![2u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
            pcm16_24k: vec![3u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
            peak: 1600,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(fsm.state(), FsmState::Speaking);
    assert_eq!(station.announces.lock().await.len(), announces_before + 1);

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_local_command_fast_path_earcon_and_followup_vs_pause() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let earcons = Arc::new(Mutex::new(Vec::<String>::new()));
    let earcons_cb = Arc::clone(&earcons);
    let local_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
    let local_cmds_cb = Arc::clone(&local_cmds);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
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
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_idle_timeout_sec: 10.0,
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
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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

    opencode.stop().await;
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
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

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
        Arc::clone(&opencode),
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_noise_gate_ignores_spikes_and_sustained_speech_arms_bounded_watchdog() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::ml_client::{VadDecision, VadState};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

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
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_input_gain: 3.0,
        realtime_fallback_local: false,
        vad_no_speech_timeout_sec: 0.14,
        vad_max_utterance_sec: 10.0,
        realtime_idle_timeout_sec: 10.0,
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
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
    //    so dialog cannot hang until vad_max_utterance_sec (10s) if Realtime WS ignores it!
    fsm.set_dialogue_settings(DialogueRuntimeSettings {
        follow_up_min_sec: 0.10,
        follow_up_base_sec: 0.10,
        follow_up_ask_bonus_sec: 0.0,
        follow_up_max_sec: 0.12,
        ..DialogueRuntimeSettings::default()
    })
    .await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_input_gain: 3.0,
        realtime_fallback_local: false,
        vad_no_speech_timeout_sec: 0.25,
        vad_max_utterance_sec: 10.0,
        realtime_idle_timeout_sec: 10.0,
        ..VoiceConfig::default()
    })
    .await;

    fsm.begin_realtime_turn_for_test(&[]).await;
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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

    opencode.stop().await;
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
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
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
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let station = SpyStation::new(Duration::from_millis(100));
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_idle_timeout_sec: 10.0,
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
        "handle_stop(true) must keep Realtime WS session alive"
    );

    // Trailing audio chunk right after abort must be ignored under realtime_ignore_audio_until
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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

    opencode.stop().await;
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
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let ml = Arc::new(SlowFollowUpVadMl {
        slow_threshold: 0.59,
        delay: Duration::from_millis(220),
    });
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        ml as Arc<dyn MlBackend>,
        Arc::clone(&opencode),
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_tier2_retry_cancels_armed_watchdog_and_clears_audio_buffer() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    // Empty decisions -> FakeMl::vad_frame returns VadState::Speaking if ever probed on stale audio
    let ml = FakeMl::new(vec![], "ложный фолбэк");
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_input_gain: 3.0,
        realtime_fallback_local: true,
        vad_no_speech_timeout_sec: 0.16,
        vad_max_utterance_sec: 10.0,
        realtime_idle_timeout_sec: 10.0,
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
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_tier3_closing_suppresses_trailing_audio_and_never_re_ducks() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::ClosingAckMode;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let ml = FakeMl::new(vec![], "unused");
    let station = SpyStation::new(Duration::ZERO);
    let duck_events = Arc::new(tokio::sync::Mutex::new(Vec::<bool>::new()));
    let duck_events_cb = Arc::clone(&duck_events);

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&opencode),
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

    let (ws_url, _ws_connects, _ws_handle) = spawn_mock_realtime_ws_server(false).await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_ws_url: ws_url,
        realtime_idle_timeout_sec: 15.0,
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
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
            pcm16_24k: vec![2u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_closed_without_fallback_returns_idle_clears_ducking_and_sends_run_end() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let ml = FakeMl::new(vec![], "unused");
    let station = SpyStation::new(Duration::from_secs(5));
    let publisher = SpyPublisher::new();
    let duck_events = Arc::new(tokio::sync::Mutex::new(Vec::<bool>::new()));
    let duck_events_cb = Arc::clone(&duck_events);

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&opencode),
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
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_fallback_local: true,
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
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_tier3_closing_brief_ack_does_not_clobber_fresh_wake() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::ClosingAckMode;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let ml = FakeMl::new(vec![], "unused");
    // 140ms announce delay so speak_one_shot("Пожалуйста!") is in flight when fresh wake arrives
    let station = SpyStation::new(Duration::from_millis(140));

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    let (ws_url, _ws_connects, _ws_handle) = spawn_mock_realtime_ws_server(false).await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_ws_url: ws_url,
        realtime_idle_timeout_sec: 15.0,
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
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_closed_does_not_abort_awaiting_approval_or_fresh_wake() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::opencode::client::OpenCodeApprovalRequest;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use tokio::sync::Notify;

    // Part A: RealtimeEvent::Closed (!should_fallback) during AwaitingApproval must NOT abort approval or force Idle
    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let ml = FakeMl::new(vec![], "unused");
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig {
            approval_timeout_sec: 5.0,
            ..DialogueConfig::default()
        },
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;

    let fsm_appr = Arc::clone(&fsm);
    let appr_task = tokio::spawn(async move {
        fsm_appr
            .handle_approval_request(OpenCodeApprovalRequest {
                request_id: "1".to_string(),
                session_id: "t-appr".to_string(),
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
        Arc::clone(&opencode),
        Arc::clone(&station2) as Arc<dyn StationBridge>,
        Arc::clone(&hooked_pub) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;
    fsm2.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        ..VoiceConfig::default()
    })
    .await;

    let (ev_tx2, ev_rx2) = mpsc::unbounded_channel();
    fsm2.attach_realtime_event_stream_for_test(ev_rx2).await;
    assert_eq!(fsm2.handle_wake_or_start(true).await, Some(0));
    ev_tx2
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_closed_still_returns_idle_after_prior_completed_local_turn() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    // emit_approval=false runs a real local OpenCode + TTS turn to completion, leaving a finished
    // JoinHandle in g.tts_worker_task (since return_to_idle runs inside ann_task before tts_worker exits).
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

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
        Arc::clone(&opencode),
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

    // 2. Switch to OpenCodeRealtime (with Continuous mode so only Closed can transition Speaking -> Idle),
    //    start a realtime turn, enter Speaking, and emit RealtimeEvent::Closed.
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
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
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_connected_watchdog_fallback_preserves_session_and_ignores_late_events() {
    use engram_core::opencode::realtime_ws::{
        i16_to_pcm16_le_bytes, RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE,
    };
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;
    use engram_core::ml_client::{VadDecision, VadState};
    use engram_core::state::ThinkingStepKind;

    let store = StateStore::new(false);
    // Manual OpenCode transport so we can hold the local fallback turn in Thinking while injecting late RealtimeEvents
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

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
        Arc::clone(&opencode),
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
        pipeline_mode: VoicePipelineMode::Realtime,
        vad_no_speech_timeout_sec: 0.06,
        realtime_idle_timeout_sec: 10.0,
        realtime_fallback_local: true,
        realtime_input_gain: 3.0,
        realtime_agc_max_gain: 24.0,
        realtime_noise_gate_peak: 55,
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

    // Wait for watchdog fallback to launch local STT + OpenCode turn (stays in Thinking waiting for OpenCode deltas)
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
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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

    // Now complete the local OpenCode turn -> local Silero TTS must deliver the real answer cleanly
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_transport_failure_fallback_schedules_reconnect_and_recovers() {
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let ml = FakeMl::new(vec![], "погода после сбоя транспорта");
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&opencode),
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
    let (ws_url, ws_connects, ws_handle) = spawn_mock_realtime_ws_server(false).await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_api_key: engram_core::config::SecretString::secret("test-alibaba-key"),
        realtime_ws_url: ws_url,
        vad_no_speech_timeout_sec: 0.06,
        realtime_idle_timeout_sec: 10.0,
        realtime_fallback_local: true,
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
        "Transport/connect failure fallback must schedule automatic Realtime WS reconnect"
    );
    assert_eq!(fsm.realtime_reconnect_attempts_for_test().await, 1);

    // 2. Wait past the 500 ms backoff and verify the scheduled reconnect actually dials
    //    the Realtime WS endpoint and transitions out of stuck "fallback" into "connecting".
    for _ in 0..50 {
        if ws_connects.load(Ordering::SeqCst) >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        ws_connects.load(Ordering::SeqCst) >= 1,
        "Scheduled reconnect must initiate Realtime WS connect"
    );
    assert_eq!(
        store.snapshot(None, None, false)["voice"]["realtime_status"],
        "connecting"
    );

    // 3. When the recovered Realtime WS session emits Connected, realtime_status returns to "connected"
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

    fsm.shutdown_realtime(None).await;
    ws_handle.abort();
    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_late_audio_after_fallback_return_to_idle_never_triggers_proactive_from_idle()
{
    use engram_core::opencode::realtime_ws::{
        i16_to_pcm16_le_bytes, RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE,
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
        let transport = TestOpenCodeBackend::new(false);
        let opencode = OpenCodeClient::new(
            OpenCodeConfig {
                mock_mode: false,
                ..OpenCodeConfig::default()
            },
            Some(store.clone()),
            Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
        );
        opencode.start().await.unwrap();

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
            Arc::clone(&opencode),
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
            pipeline_mode: VoicePipelineMode::Realtime,
            vad_no_speech_timeout_sec: 0.06,
            realtime_idle_timeout_sec: 15.0,
            realtime_fallback_local: true,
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
                pcm16_24k: vec![2u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
        opencode.stop().await;
    }

    // Part B: OpenAI starts streaming late audio DURING local fallback without AssistantTurnDone
    // (realtime_stale_response_in_flight == true). On return_to_idle(), FSM recycles the polluted
    // WebRTC session so trailing chunks cannot leak into Idle even after suppression expires.
    {
        let store = StateStore::new(false);
        let transport = TestOpenCodeBackend::new(false);
        let opencode = OpenCodeClient::new(
            OpenCodeConfig {
                mock_mode: false,
                ..OpenCodeConfig::default()
            },
            Some(store.clone()),
            Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
        );
        opencode.start().await.unwrap();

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
            Arc::clone(&opencode),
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
            pipeline_mode: VoicePipelineMode::Realtime,
            vad_no_speech_timeout_sec: 0.06,
            realtime_idle_timeout_sec: 15.0,
            realtime_fallback_local: true,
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
                pcm16_24k: vec![3u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
        opencode.stop().await;
    }
}

#[tokio::test]
async fn test_realtime_late_audio_after_fallback_to_followup_resume_is_suppressed() {
    use engram_core::opencode::realtime_ws::{
        i16_to_pcm16_le_bytes, RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE,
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
        let transport = TestOpenCodeBackend::new(false);
        let opencode = OpenCodeClient::new(
            OpenCodeConfig {
                mock_mode: false,
                ..OpenCodeConfig::default()
            },
            Some(store.clone()),
            Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
        );
        opencode.start().await.unwrap();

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
            Arc::clone(&opencode),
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
            pipeline_mode: VoicePipelineMode::Realtime,
            vad_no_speech_timeout_sec: 0.06,
            realtime_idle_timeout_sec: 15.0,
            realtime_fallback_local: true,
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
                pcm16_24k: vec![4u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
        opencode.stop().await;
    }

    // Part B: OpenAI started sending late audio DURING local fallback (no AssistantTurnDone) ->
    // transitioning into FollowUp recycles the polluted session before FollowUp + followup_resume.
    {
        let store = StateStore::new(false);
        let transport = TestOpenCodeBackend::new(false);
        let opencode = OpenCodeClient::new(
            OpenCodeConfig {
                mock_mode: false,
                ..OpenCodeConfig::default()
            },
            Some(store.clone()),
            Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
        );
        opencode.start().await.unwrap();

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
            Arc::clone(&opencode),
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
            pipeline_mode: VoicePipelineMode::Realtime,
            vad_no_speech_timeout_sec: 0.06,
            realtime_idle_timeout_sec: 15.0,
            realtime_fallback_local: true,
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
                pcm16_24k: vec![5u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
        opencode.stop().await;
    }
}

#[tokio::test]
async fn test_realtime_clear_pending_audio_called_on_all_turn_boundaries() {
    use engram_core::opencode::realtime_ws::{
        i16_to_pcm16_le_bytes, RealtimeEvent, RealtimeWsSession, REALTIME_STREAM_SAMPLE_RATE,
    };
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::{ClosingAckMode, DialogueMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let ml = FakeMl::new(vec![], "");
    let station = SpyStation::new(Duration::from_millis(40));
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn MlBackend>,
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    let (ws_url, _ws_connects, _ws_handle) = spawn_mock_realtime_ws_server(false).await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_ws_url: ws_url,
        realtime_idle_timeout_sec: 15.0,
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
        RealtimeWsSession::new_stub_for_test(Arc::clone(&opencode));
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
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
        RealtimeWsSession::new_stub_for_test(Arc::clone(&opencode));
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
        RealtimeWsSession::new_stub_for_test(Arc::clone(&opencode));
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
    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_tier2_retry_from_local_fallback_restores_realtime_turn_active() {
    use engram_core::opencode::realtime_ws::{
        i16_to_pcm16_le_bytes, RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE,
    };
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;
    use engram_core::ml_client::{VadDecision, VadState};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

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
        Arc::clone(&opencode),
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
        pipeline_mode: VoicePipelineMode::Realtime,
        vad_no_speech_timeout_sec: 0.06,
        realtime_idle_timeout_sec: 15.0,
        realtime_fallback_local: true,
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
            pcm16_24k: vec![1u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_tts_error_during_local_fallback_schedules_idle_teardown() {
    use engram_core::opencode::realtime_ws::{i16_to_pcm16_le_bytes, RealtimeEvent};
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
    let transport = TestOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let ml = Arc::new(FailingTtsMl {
        stt_calls: AtomicUsize::new(0),
    });
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn MlBackend>,
        Arc::clone(&opencode),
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
        pipeline_mode: VoicePipelineMode::Realtime,
        vad_no_speech_timeout_sec: 0.06,
        realtime_idle_timeout_sec: 15.0,
        realtime_fallback_local: true,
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

    // Watchdog falls back -> local OpenCode replies -> TTS fails -> recover_pipeline_error returns to Idle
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_transport_failure_defers_reconnect_until_local_fallback_finishes() {
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    // Manual OpenCode transport so we hold the local fallback OpenCode turn in Thinking past the 500ms backoff
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let ml = FakeMl::new(vec![], "долгий локальный запрос");
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn MlBackend>,
        Arc::clone(&opencode),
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
    let (ws_url, ws_connects, ws_handle) = spawn_mock_realtime_ws_server(false).await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_api_key: engram_core::config::SecretString::secret("test-alibaba-key"),
        realtime_ws_url: ws_url,
        vad_no_speech_timeout_sec: 0.06,
        realtime_idle_timeout_sec: 10.0,
        realtime_fallback_local: true,
        ..VoiceConfig::default()
    })
    .await;

    // Transport failure (!realtime_connected): watchdog falls back to local STT+OpenCode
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

    // Wait 650ms (past the 500ms first backoff): while local session/prompt is still active,
    // background reconnect MUST stay deferred without burning attempts or dialing WS.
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
    assert_eq!(
        ws_connects.load(Ordering::SeqCst),
        0,
        "Realtime WS reconnect must not compete with active local fallback turn"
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
        if ws_connects.load(Ordering::SeqCst) >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        ws_connects.load(Ordering::SeqCst) >= 1,
        "deferred reconnect must initiate Realtime WS connect after local fallback finishes"
    );

    fsm.shutdown_realtime(None).await;
    ws_handle.abort();
    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_abort_after_audio_stops_session_and_blocks_orphan_reply() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let ml = FakeMl::new(vec![], "тише");
    let station = SpyStation::new(Duration::ZERO);
    let duck_events = Arc::new(Mutex::new(Vec::<bool>::new()));
    let duck_events_cb = Arc::clone(&duck_events);

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&opencode),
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

    let (ws_url, ws_connects, ws_handle) = spawn_mock_realtime_ws_server(false).await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_api_key: engram_core::config::SecretString::secret("test-alibaba-key"),
        realtime_ws_url: ws_url,
        realtime_fallback_local: true,
        realtime_idle_timeout_sec: 15.0,
        ..VoiceConfig::default()
    })
    .await;

    // Ensure voice_thread_id is initialized
    let tid = fsm.ensure_voice_thread().await.unwrap();
    assert_eq!(tid, "thr_1");

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    // 1. VoiceStart + PCM audio frames (simulating "Алиса, тише" streamed before Pulsar aborts)
    assert_eq!(fsm.handle_wake_or_start(true).await, Some(0));
    assert_eq!(fsm.state(), FsmState::Listening);
    let pcm_frame: Vec<u8> = [0x40, 0x10].repeat(320); // 20ms @ 16kHz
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
        let has_interrupt = sent
            .iter()
            .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("session/interrupt"));
        assert!(
            has_interrupt,
            "handle_stop(abort=true) while delegation in flight must send session/interrupt"
        );
    }

    // 3. Wait for background reconnect task (~500ms backoff) to dial Realtime WS
    for _ in 0..40 {
        if ws_connects.load(Ordering::SeqCst) >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        ws_connects.load(Ordering::SeqCst) >= 1,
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
            pcm16_24k: vec![2u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
    ws_handle.abort();
    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_rapid_consecutive_aborts_do_not_trigger_fallback() {
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let ml = FakeMl::new(vec![], "тише");
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn engram_core::ml_client::MlBackend>,
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    let (ws_url, _ws_connects, ws_handle) = spawn_mock_realtime_ws_server(false).await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_api_key: engram_core::config::SecretString::secret("test-alibaba-key"),
        realtime_ws_url: ws_url,
        realtime_fallback_local: true,
        realtime_idle_timeout_sec: 15.0,
        ..VoiceConfig::default()
    })
    .await;

    let pcm_frame: Vec<u8> = [0x30, 0x08].repeat(320);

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
    ws_handle.abort();
    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_local_command_does_not_double_execute_with_delegation() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let local_cmds = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
    let local_cmds_cb = Arc::clone(&local_cmds);
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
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

    let (ws_url, ws_connects, ws_handle) = spawn_mock_realtime_ws_server(false).await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_api_key: engram_core::config::SecretString::secret("test-alibaba-key"),
        realtime_ws_url: ws_url,
        realtime_idle_timeout_sec: 15.0,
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
        pcm16_24k: vec![2u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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

    // Background reconnect should dial Realtime WS after backoff
    for _ in 0..40 {
        if ws_connects.load(Ordering::SeqCst) >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        ws_connects.load(Ordering::SeqCst) >= 1,
        "local command interception must schedule background realtime reconnect"
    );

    fsm.shutdown_realtime(None).await;
    ws_handle.abort();
    opencode.stop().await;
}

#[tokio::test]
async fn test_proactive_from_idle_requires_delegation_and_disables_followup() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let station = SpyStation::new(Duration::from_millis(20));
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_idle_timeout_sec: 0.08,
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
            pcm16_24k: vec![2u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
            pcm16_24k: vec![2u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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

    // 3. Long OpenCode delegation: tool executes past idle timeout, completes via on_opencode_turn_completed,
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
            pcm16_24k: vec![3u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
            pcm16_24k: vec![4u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
            peak: 2400,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(station.announces.lock().await.len(), 2);
    assert_eq!(fsm.state(), FsmState::Idle);

    fsm.shutdown_realtime(None).await;
    opencode.stop().await;
}

#[tokio::test]
async fn test_pulsar_wake_sound_suppressed_during_dialogue_and_restored_on_idle_and_reconnect() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::opencode::client::OpenCodeApprovalRequest;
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
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig {
            follow_up_timeout_sec: 0.12,
            approval_timeout_sec: 5.0,
            ..DialogueConfig::default()
        },
        store.clone(),
        FakeMl::new(vec![], "ок"),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;
    let (ws_url, _ws_connects, _ws_handle) = spawn_mock_realtime_ws_server(false).await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_ws_url: ws_url,
        realtime_idle_timeout_sec: 15.0,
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
            pcm16_24k: vec![2u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
            .handle_approval_request(OpenCodeApprovalRequest {
                request_id: "42".to_string(),
                session_id: "t-bg".to_string(),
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
    opencode.stop().await;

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
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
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
        let transport = TestOpenCodeBackend::new(false);
        let opencode = OpenCodeClient::new(
            OpenCodeConfig {
                mock_mode: false,
                ..OpenCodeConfig::default()
            },
            Some(store.clone()),
            Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
        );
        opencode.start().await.unwrap();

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
            Arc::clone(&opencode),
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
        let (ws_url, ws_connects, ws_handle) = spawn_mock_realtime_ws_server(false).await;
        fsm.configure_voice(VoiceConfig {
            pipeline_mode: VoicePipelineMode::Realtime,
            realtime_api_key: engram_core::config::SecretString::secret("test-alibaba-key"),
            realtime_ws_url: ws_url,
            realtime_fallback_local: true,
            realtime_idle_timeout_sec: 15.0,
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
        let pcm_frame: Vec<u8> = [0x40, 0x10].repeat(320);
        fsm.handle_audio_frame(&pcm_frame).await;
        // Inject an active stream clip via a FollowUp/Speaking transition? Instead, test both:
        // 1) Directly race handle_stop(true) with a queued Closed/Error event.
        //    To also exercise the abort_clip await window, first create a clip in FollowUp:
        ev_tx
            .send(RealtimeEvent::AssistantAudioChunk {
                pcm16_24k: vec![2u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
        for _ in 0..40 {
            if ws_connects.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            ws_connects.load(Ordering::SeqCst) >= 1,
            "is_error_case={is_error_case}: reconnect must be scheduled after abort race"
        );

        fsm.shutdown_realtime(None).await;
        ws_handle.abort();
        opencode.stop().await;
    }
}

#[tokio::test]
async fn test_realtime_late_user_transcript_after_fast_mcp_delegation_does_not_duplicate_or_cutoff() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let local_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
    let local_cmds_cb = Arc::clone(&local_cmds);
    let station = SpyStation::new(Duration::from_millis(40));
    let publisher = SpyPublisher::new();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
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

    let (ws_url, _ws_connects, _ws_handle) = spawn_mock_realtime_ws_server(false).await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_ws_url: ws_url,
        realtime_idle_timeout_sec: 15.0,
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
            pcm16_24k: vec![2u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_proactive_window_reset_on_new_turn_and_sync_reply_and_idle_timer_on_return_to_idle() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_idle_timeout_sec: 0.12,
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
            pcm16_24k: vec![2u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
            pcm16_24k: vec![3u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
            pcm16_24k: vec![4u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_handle_stop_abort_cancels_thinking_state() {
    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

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
        Arc::clone(&opencode),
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_web_live_voice_routes_audio_to_browser_and_keeps_station_silent() {
    use engram_core::dialogue::fsm::WebVoiceOutEvent;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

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
        Arc::clone(&opencode),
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

    // Browser PCM16 frame triggers Local VAD -> STT -> OpenCode -> streaming TTS over WebVoiceOutEvent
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_web_live_disconnect_never_plays_on_station_for_proactive_or_background_notifications() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::fsm::ResponseAudioTarget;
    use engram_core::dialogue::notifications::GentleNotificationQueue;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    let (ws_url, _ws_connects, _ws_handle) = spawn_mock_realtime_ws_server(false).await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_ws_url: ws_url,
        realtime_idle_timeout_sec: 15.0,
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

    // OpenCode starts delegating a task while the web session is active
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

    // 3. Delegation finishes and Realtime WS sends proactive audio while FSM is Idle
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_24k: vec![4u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
    opencode.stop().await;
}

#[tokio::test]
async fn test_web_live_disconnect_during_thinking_preserves_opencode_turn_and_silences_station() {
    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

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
        Arc::clone(&opencode),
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

    // User locks their phone while OpenCode is still Thinking
    fsm.stop_web_live_session(session_id).await;

    // OpenCode must NOT have received turn/interrupt!
    let interrupted = transport
        .sent
        .lock()
        .await
        .iter()
        .any(|v| v.get("method").and_then(|m| m.as_str()) == Some("session/interrupt"));
    assert!(
        !interrupted,
        "Locking phone during Thinking must NOT interrupt the in-flight OpenCode turn"
    );

    // OpenCode finishes thinking and emits the reply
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

    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_watchdog_skips_silero_vad_fallback_below_noise_gate_peak() {
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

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
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        vad_no_speech_timeout_sec: 0.06,
        realtime_fallback_local: true,
        realtime_noise_gate_peak: 55,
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
    opencode.stop().await;
}

#[tokio::test]
async fn test_opencode_session_payloads_and_config_json_render() {
    let transport = TestOpenCodeBackend::new(false);
    let client = OpenCodeClient::new(
        OpenCodeConfig {
            provider: "qwen".to_string(),
            working_model: "qwen3.8-omni-flash".to_string(),
            interactive_effort: "medium".to_string(),
            reasoning_summary: "detailed".to_string(),
            ..OpenCodeConfig::default()
        },
        None,
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    client.start().await.unwrap();

    // 1. create_session carries system instructions
    let sid = client
        .create_session("You are ENGRAM.", None, None)
        .await
        .unwrap();
    assert_eq!(sid, "thr_1");

    // 2. resume_session verifies session via GET and updates session instructions
    let resumed = client
        .resume_session(&sid, "Resumed instructions.")
        .await
        .unwrap();
    assert_eq!(resumed, "thr_1");

    // 3. send_prompt fills full model id, system instructions, reasoning effort & summary
    let _turn_id = client
        .send_prompt(&sid, "Проверь статус", PromptOptions::default())
        .await
        .unwrap();

    {
        let sent = transport.sent.lock().await;
        let create = sent
            .iter()
            .find(|m| m.get("method").and_then(|v| v.as_str()) == Some("session/create"))
            .expect("missing session/create");
        assert_eq!(create["params"]["system"], "You are ENGRAM.");

        let get = sent
            .iter()
            .find(|m| m.get("method").and_then(|v| v.as_str()) == Some("session/get"))
            .expect("missing session/get");
        assert_eq!(get["params"]["sessionId"], "thr_1");

        let prompt = sent
            .iter()
            .find(|m| m.get("method").and_then(|v| v.as_str()) == Some("session/prompt"))
            .expect("missing session/prompt");
        assert_eq!(prompt["params"]["sessionId"], "thr_1");
        assert_eq!(prompt["params"]["model"], "qwen/qwen3.8-omni-flash");
        assert_eq!(prompt["params"]["system"], "Resumed instructions.");
        assert_eq!(prompt["params"]["reasoningEffort"], "medium");
        assert_eq!(prompt["params"]["reasoningSummary"], "detailed");
        assert_eq!(prompt["params"]["delivery"], "steer");
    }

    // 4. opencode.json rendering includes DashScope provider, -notools alias, and {env:OPENCODE_PROVIDER_API_KEY}
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("opencode_home/opencode.json");
    let default_env = HashMap::new();
    let default_cfg = AppConfig::load_from_map(&default_env);
    assert!(render_opencode_config_json(&default_cfg.opencode, &out, &default_env).unwrap());
    let default_doc: Value =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(default_doc["model"], "qwen/qwen3.8-omni-flash");
    assert_eq!(
        default_doc["providers"]["qwen"]["settings"]["apiKey"],
        "{env:OPENCODE_PROVIDER_API_KEY}"
    );
    assert_eq!(
        default_doc["providers"]["qwen"]["models"]["qwen3.8-omni-flash"]["body"]["tool_choice"],
        "auto"
    );
    assert!(
        default_doc["providers"]["qwen"]["models"]["qwen3.8-omni-flash-notools"]["body"]
            .get("tool_choice")
            .is_none()
    );

    let custom_env = HashMap::from([
        ("OPENCODE_WORKSPACE_ID".to_string(), "ws-demo".to_string()),
        ("OPENCODE_REGION".to_string(), "ap-southeast-1".to_string()),
        ("OPENCODE_INTERACTIVE_EFFORT".to_string(), "high".to_string()),
        ("OPENCODE_PERMISSION_MODE".to_string(), "read-only".to_string()),
    ]);
    let custom_cfg = AppConfig::load_from_map(&custom_env);
    assert!(render_opencode_config_json(&custom_cfg.opencode, &out, &custom_env).unwrap());
    let custom_doc: Value =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(
        custom_doc["providers"]["qwen"]["settings"]["baseURL"],
        "https://ws-demo.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1"
    );
    assert_eq!(
        custom_doc["providers"]["qwen"]["models"]["qwen3.8-omni-flash"]["body"]["reasoning_effort"],
        "high"
    );
    assert_eq!(custom_doc["permissions"][0]["effect"], "deny");

    client.stop().await;
}

#[tokio::test]
async fn test_realtime_fast_delegation_race_preserves_proactive_window_and_records_delegation_ms() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    // 80ms announce delay creates a deterministic window where on_opencode_turn_completed
    // arrives DURING filler playback before the filler announce finishes.
    let station = SpyStation::new(Duration::from_millis(80));
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_idle_timeout_sec: 10.0,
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
            pcm16_24k: vec![2u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
            pcm16_24k: vec![3u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
    opencode.stop().await;
}

#[tokio::test]
async fn test_warm_realtime_idle_compaction_tears_down_compacts_and_rewarms() {
    use engram_core::opencode::realtime_ws::RealtimeEvent;
    use engram_core::config::{VoiceConfig, VoicePipelineMode};

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            voice_thread_compact_tokens: 1_000,
            voice_thread_rotate_max_tokens: 50_000,
            voice_thread_maintenance_idle_sec: 0.05,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    let (ws_url, ws_connects, ws_handle) = spawn_mock_realtime_ws_server(false).await;
    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_api_key: engram_core::config::SecretString::secret("test-alibaba-key"),
        realtime_ws_url: ws_url,
        realtime_idle_timeout_sec: 60.0,
        ..VoiceConfig::default()
    })
    .await;
    let tid = fsm.ensure_voice_thread().await.unwrap();
    assert_eq!(tid, "thr_1");

    // Record one completed turn on thr_1 before attaching warm Realtime WS so turns_since_compact >= 1.
    transport.emit_completed(&tid, "turn-prior-1", None).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Warm Realtime WS stays connected in Idle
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
    transport
        .emit_token_usage(&tid, "turn-usage-1", 1500, 100)
        .await;
    tokio::time::sleep(Duration::from_millis(25)).await;

    // Schedule idle maintenance -> after 50ms, tears down Realtime WS and runs session/compact
    fsm.schedule_voice_thread_maintenance().await;
    let mut saw_compact = false;
    for _ in 0..60 {
        let sent = transport.sent.lock().await;
        if sent
            .iter()
            .any(|m| m.get("method").and_then(|v| v.as_str()) == Some("session/compact"))
        {
            saw_compact = true;
            break;
        }
        drop(sent);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        saw_compact,
        "expected session/compact after maintenance_idle_sec while warm Realtime WS was idle; record={:?}, sent={:?}",
        fsm.voice_thread_record().await,
        transport.sent.lock().await.iter().filter_map(|m| m.get("method")).collect::<Vec<_>>()
    );
    assert!(
        ev_tx.is_closed(),
        "Realtime WS session must tear down cleanly before session/compact"
    );

    // Server signals compaction complete -> FSM resets token count and re-warms Realtime WS
    transport.emit_compacted(&tid, "turn-compact-1").await;
    transport.emit_completed(&tid, "turn-compact-1", None).await;

    for _ in 0..80 {
        if ws_connects.load(Ordering::SeqCst) >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        ws_connects.load(Ordering::SeqCst) >= 1,
        "expected Realtime WS to re-warm after compaction completes"
    );
    let rec = fsm.voice_thread_record().await.expect("voice_thread_record");
    assert_eq!(rec.compaction_count, 1);
    assert_eq!(rec.last_input_tokens, 0);

    fsm.shutdown_realtime(None).await;
    ws_handle.abort();
    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_failed_delegation_clears_in_flight_unless_active_turn_set() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;
    use engram_core::dialogue::thread_lifecycle::VoiceThreadAction;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            voice_thread_compact_tokens: 1_000,
            voice_thread_rotate_max_tokens: 50_000,
            voice_thread_maintenance_idle_sec: 10.0,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_idle_timeout_sec: 60.0,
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
    transport.emit_token_usage(&tid, "turn-u", 1500, 50).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;

    // Part A: No OpenCode turn (active_turn_id == None).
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
            pcm16_24k: vec![2u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
            pcm16_24k: vec![2u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
    // First arm delegation_in_flight while idle, then start a OpenCode turn so active_turn_id is Some(...).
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
            pcm16_24k: vec![3u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
    opencode.stop().await;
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
    assert_eq!(legacy_cfg.opencode.reasoning_summary, "concise");

    // Canonical env vars take precedence over legacy names
    let mut both_env = legacy_env.clone();
    both_env.insert(
        "OPENCODE_VOICE_THREAD_FILE".to_string(),
        "/tmp/canonical_voice_thread.json".to_string(),
    );
    both_env.insert(
        "MEMORY_SEMANTIC_CACHE_FILE".to_string(),
        "/tmp/canonical_semantic_cache.json".to_string(),
    );
    both_env.insert("OPENCODE_REASONING_SUMMARY".to_string(), "invalid".to_string());
    let both_cfg = AppConfig::load_from_map(&both_env);
    assert_eq!(
        both_cfg.memory.voice_thread_file,
        std::path::PathBuf::from("/tmp/canonical_voice_thread.json")
    );
    assert_eq!(
        both_cfg.memory.semantic_cache_file,
        std::path::PathBuf::from("/tmp/canonical_semantic_cache.json")
    );
    // Invalid OPENCODE_REASONING_SUMMARY env var is preserved (trimmed/lowercased) so
    // validate_runtime() rejects typos consistently with permission_mode/transport.
    assert_eq!(both_cfg.opencode.reasoning_summary, "invalid");
    assert!(both_cfg.validate_runtime().is_err());
    both_env.insert("OPENCODE_REASONING_SUMMARY".to_string(), " DETAILED ".to_string());
    let valid_cfg = AppConfig::load_from_map(&both_env);
    assert_eq!(valid_cfg.opencode.reasoning_summary, "detailed");
    assert!(valid_cfg.validate_runtime().is_ok());

    // 2. VoiceThreadSettings tracks pipeline_mode: switching Local -> OpenCodeRealtime
    //    forces ensure_voice_thread to start a fresh thread without local-only directives.
    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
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
        pipeline_mode: VoicePipelineMode::Realtime,
        ..VoiceConfig::default()
    })
    .await;
    let tid_rt = fsm.ensure_voice_thread().await.unwrap();
    assert_eq!(tid_rt, "thr_2");

    let sent = transport.sent.lock().await;
    let starts: Vec<&Value> = sent
        .iter()
        .filter(|m| m.get("method").and_then(|v| v.as_str()) == Some("session/create"))
        .collect();
    assert_eq!(starts.len(), 2);
    let local_instr = starts[0]["params"]["system"]
        .as_str()
        .unwrap_or("");
    let rt_instr = starts[1]["params"]["system"]
        .as_str()
        .unwrap_or("");
    assert!(local_instr.contains("[[D:ASK]]"));
    assert!(local_instr.contains("[[CHOICES:"));
    assert!(!rt_instr.contains("[[D:ASK]]"));
    assert!(rt_instr.contains("[[CHOICES:"));

    drop(sent);
    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_filler_audio_before_delegation_started_marks_filler_turn() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let station = SpyStation::new(Duration::from_millis(80));
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_idle_timeout_sec: 10.0,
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
            pcm16_24k: vec![2u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_delegation_failed_mid_filler_preserves_proactive_error_reply() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::dialogue::policy::DialogueMode;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let station = SpyStation::new(Duration::from_millis(80));
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    fsm.configure_voice(VoiceConfig {
        pipeline_mode: VoicePipelineMode::Realtime,
        realtime_idle_timeout_sec: 10.0,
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
            pcm16_24k: vec![2u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
            pcm16_24k: vec![3u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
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
    opencode.stop().await;
}

#[tokio::test]
async fn test_realtime_ws_response_cancel_interrupts_inflight_opencode_delegation() {
    use engram_core::opencode::realtime_ws::{RealtimeEvent, RealtimeWsConfig, RealtimeWsSession};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured_client_msgs = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
    let msgs_srv = Arc::clone(&captured_client_msgs);

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            json!({
                "type": "session.created",
                "session": { "id": "sess-cancel-test" }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        if let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(txt))) = ws.next().await {
            if let Ok(v) = serde_json::from_str::<Value>(txt.as_str()) {
                msgs_srv.lock().await.push(v);
            }
        }

        // Trigger ask_engram_agent delegation that will stay in-flight until cancelled.
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            json!({
                "type": "response.function_call_arguments.done",
                "call_id": "call-cancel-1",
                "name": "ask_engram_agent",
                "arguments": "{\"request\":\"Проверь долгую задачу\"}"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        while let Some(Ok(msg)) = ws.next().await {
            if let tokio_tungstenite::tungstenite::Message::Text(txt) = msg {
                if let Ok(v) = serde_json::from_str::<Value>(txt.as_str()) {
                    msgs_srv.lock().await.push(v);
                }
            }
        }
    });

    // Manual backend (auto_reply = false) keeps run_prompt_and_collect in flight.
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: false,
            ..OpenCodeConfig::default()
        },
        None,
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();
    let oc_sid = opencode.create_session("", None, None).await.unwrap();

    let rt = RealtimeWsSession::start(
        Arc::clone(&opencode),
        oc_sid.clone(),
        RealtimeWsConfig {
            ws_url: format!("ws://{addr}/api-ws/v1/realtime"),
            model: "qwen3.8-omni-flash-realtime".to_string(),
            api_key: "test-key".to_string(),
            workspace_id: "ws-test".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let mut rx = rt.take_event_rx().await.unwrap();
    let mut saw_delegation = false;
    for _ in 0..8 {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            if matches!(ev, RealtimeEvent::DelegationStarted { ref step_id } if step_id == "call-cancel-1") {
                saw_delegation = true;
                break;
            }
        }
    }
    assert!(saw_delegation, "expected DelegationStarted for call-cancel-1");

    // Wait until the OpenCode prompt has actually been dispatched and is in flight.
    for _ in 0..40 {
        let sent = transport.sent.lock().await;
        if sent.iter().any(|m| m["method"] == "session/prompt") {
            break;
        }
        drop(sent);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        transport
            .sent
            .lock()
            .await
            .iter()
            .any(|m| m["method"] == "session/prompt"),
        "expected in-flight OpenCode delegation prompt before cancel"
    );

    // Trigger barge-in cancel while OpenCode delegation is still running.
    rt.send_response_cancel().unwrap();

    let mut saw_cancelled_step = false;
    for _ in 0..8 {
        if let Ok(Some(RealtimeEvent::StepCompleted {
            step_id,
            is_failed,
            ..
        })) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await
        {
            if step_id == "call-cancel-1" && is_failed {
                saw_cancelled_step = true;
                break;
            }
        }
    }
    assert!(
        saw_cancelled_step,
        "response.cancel must emit failed StepCompleted for aborted delegation"
    );

    // Wait briefly and verify OpenCode interrupt_session + WS response.cancel were both sent.
    for _ in 0..40 {
        let has_interrupt = transport
            .sent
            .lock()
            .await
            .iter()
            .any(|m| m["method"] == "session/interrupt" && m["params"]["sessionId"] == oc_sid);
        let has_cancel = captured_client_msgs
            .lock()
            .await
            .iter()
            .any(|m| m["type"] == "response.cancel");
        if has_interrupt && has_cancel {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(
        transport
            .sent
            .lock()
            .await
            .iter()
            .any(|m| m["method"] == "session/interrupt" && m["params"]["sessionId"] == oc_sid),
        "response.cancel during active delegation must interrupt the OpenCode session"
    );

    // Even if a late completion arrives from OpenCode, cancelled delegation must NOT post tool output.
    transport.emit_delta(&oc_sid, "trn_1", "Поздний ответ").await;
    transport.emit_completed(&oc_sid, "trn_1", None).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    rt.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;

    let msgs = captured_client_msgs.lock().await;
    assert!(
        msgs.iter().any(|m| m["type"] == "response.cancel"),
        "expected response.cancel frame over Realtime WS"
    );
    assert!(
        !msgs.iter().any(|m| m["type"] == "conversation.item.create"),
        "cancelled delegation must not send stale function_call_output"
    );
    assert!(
        !msgs.iter().any(|m| m["type"] == "response.create"),
        "cancelled delegation must not send stale response.create"
    );

    opencode.stop().await;
}

#[tokio::test]
async fn test_http_threads_history_search_and_dialogue_reset_e2e() {
    use engram_core::db::{ConversationDb, NewMessage, NewThread, ThreadCounterBump};
    use engram_core::dialogue::fsm::StationBridge;

    struct NoopStation;
    #[async_trait]
    impl StationBridge for NoopStation {
        async fn send_run_start(&self) {}
        async fn send_stt_end(&self, _text: &str) {}
        async fn send_run_end(&self) {}
        async fn announce(&self, _u: &str, _t: &str, _sc: bool, _to: Duration) -> bool {
            true
        }
    }

    let tmp = tempfile::TempDir::new().unwrap();
    let db = Arc::new(ConversationDb::open(tmp.path().join("engram.db")).unwrap());
    let now_ms = chrono::Utc::now().timestamp_millis();

    let thr = db.create_thread(NewThread::new(now_ms - 10_000)).await.unwrap();
    db.insert_message(
        NewMessage {
            id: "e2e-m1".into(),
            thread_id: thr.id.clone(),
            turn_id: Some("t-e2e".into()),
            role: "user".into(),
            kind: Some("message".into()),
            channel: Some("web_text".into()),
            content: "Расскажи про телескоп Хаббл".into(),
            reasoning_summary: None,
            choices_json: None,
            task_ref_json: None,
            interrupted: false,
            latency_json: None,
            created_at_ms: now_ms - 9_000,
            consolidate_eligible: true,
        },
        Some(ThreadCounterBump {
            dialogue_turns_delta: 1,
            turns_since_compact_delta: 1,
            transcript_chars_delta: 60,
            last_user_turn_at_ms: Some(now_ms - 9_000),
            fallback_title: Some("Телескоп Хаббл".into()),
        }),
    )
    .await
    .unwrap();

    let mut cfg = AppConfig::default();
    cfg.server.host = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.admin_host = "127.0.0.1".into();
    cfg.server.admin_port = 0;

    let store = StateStore::new(false);
    let server = EngramHttpServer::new(cfg.clone(), store.clone());
    let mut oc_cfg = cfg.opencode.clone();
    oc_cfg.mock_mode = true;
    let opencode = OpenCodeClient::new(oc_cfg, Some(store.clone()), None);
    opencode.start().await.unwrap();

    let fsm = DialogueFsm::new(
        cfg.dialogue.clone(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::new(NoopStation),
        server.clips(),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.configure_db(Arc::clone(&db)).await;
    server.set_dialogue_fsm(Arc::clone(&fsm)).await;
    server.start().await.unwrap();

    let base = format!("http://127.0.0.1:{}", server.admin_bound_port());
    let client = reqwest::Client::new();

    let threads_res: Value = client
        .get(format!("{base}/api/threads"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(threads_res["ok"], true);
    assert_eq!(threads_res["active_thread_id"], thr.id);

    let search_res: Value = client
        .get(format!("{base}/api/threads/search"))
        .query(&[("q", "Хаббл")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(search_res["results"].as_array().unwrap().len(), 1);
    assert_eq!(search_res["results"][0]["thread_id"], thr.id);

    let not_found = client
        .get(format!("{base}/api/threads/does-not-exist/messages"))
        .send()
        .await
        .unwrap();
    assert_eq!(not_found.status(), reqwest::StatusCode::NOT_FOUND);

    let reset_res: Value = client
        .post(format!("{base}/api/dialogue/reset"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reset_res["ok"], true);
    assert_ne!(reset_res["thread_id"], thr.id);

    server.stop().await;
    opencode.stop().await;
}

// =========================================================================
// Acceptance tests: OpenCode v2.6.7 config invariants, /api/dialogue/interrupt,
// [ACTIVE_TASKS] prompt injection, and BackgroundTaskManager enrichment
// =========================================================================

fn eval_opencode_permission_effect<'a>(rules: &'a [Value], action: &str) -> &'a str {
    let mut effect = "deny";
    for rule in rules {
        let Some(pat) = rule.get("action").and_then(|v| v.as_str()) else {
            continue;
        };
        let matched = if pat == "*" {
            true
        } else if let Some(prefix) = pat.strip_suffix('*') {
            action.starts_with(prefix)
        } else {
            pat == action
        };
        if matched {
            if let Some(eff) = rule.get("effect").and_then(|v| v.as_str()) {
                effect = eff;
            }
        }
    }
    effect
}

#[test]
fn test_acceptance_opencode_v267_config_agents_variants_and_permissions() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("opencode.json");

    // 1. Default config (interactive_effort=low, background_effort=low, permission_mode=allow)
    let env = HashMap::from([("OPENCODE_WORKSPACE_ID".to_string(), "ws-acc".to_string())]);
    let cfg = AppConfig::load_from_map(&env);
    assert_eq!(cfg.opencode.interactive_effort, "low");
    assert_eq!(cfg.opencode.background_effort, "low");

    assert!(render_opencode_config_json(&cfg.opencode, &out, &env).unwrap());
    let raw = std::fs::read_to_string(&out).unwrap();
    assert!(
        !raw.contains("thinking_budget"),
        "rendered opencode.json must never include thinking_budget"
    );
    let doc: Value = serde_json::from_str(&raw).unwrap();

    assert_eq!(doc["default_agent"], "engram_voice");
    assert_eq!(doc["experimental"]["location_idle_timeout"], false);

    // Main working model + all 4 effort variants
    let main_model = &doc["providers"]["qwen"]["models"]["qwen3.8-omni-flash"];
    assert_eq!(main_model["modelID"], "qwen3.8-omni-flash");
    assert_eq!(main_model["settings"]["reasoningEffort"], "low");
    assert_eq!(main_model["body"]["reasoning_effort"], "low");
    assert_eq!(main_model["body"]["enable_thinking"], true);
    assert_eq!(main_model["body"]["tool_choice"], "auto");

    let variants = main_model["variants"].as_array().expect("variants array");
    assert_eq!(variants.len(), 4);
    for (idx, (eff, expected_thinking)) in [
        ("none", false),
        ("low", true),
        ("medium", true),
        ("high", true),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(variants[idx]["id"], eff);
        assert_eq!(variants[idx]["settings"]["reasoningEffort"], eff);
        assert_eq!(variants[idx]["body"]["reasoning_effort"], eff);
        assert_eq!(variants[idx]["body"]["enable_thinking"], expected_thinking);
        assert!(variants[idx]["body"].get("thinking_budget").is_none());
    }

    // -notools alias uses camelCase modelID, no id, no tool_choice, thinking disabled
    let notools = &doc["providers"]["qwen"]["models"]["qwen3.8-omni-flash-notools"];
    assert_eq!(notools["modelID"], "qwen3.8-omni-flash");
    assert!(notools.get("id").is_none());
    assert!(notools["body"].get("tool_choice").is_none());
    assert_eq!(notools["body"]["enable_thinking"], false);

    // All MCP servers expose direct tools with codemode: false
    for srv in ["engram-media", "engram-tasks", "engram-memory"] {
        assert_eq!(doc["mcp"]["servers"][srv]["codemode"], false);
        assert_eq!(doc["mcp"]["servers"][srv]["disabled"], false);
    }

    // engram_voice permissions: denies slow/shell/browser tools, allows fast router tools
    assert_eq!(
        doc["agents"]["engram_voice"]["model"],
        "qwen/qwen3.8-omni-flash#none"
    );
    let voice_rules = doc["agents"]["engram_voice"]["permissions"]
        .as_array()
        .expect("voice permissions array");
    for denied in [
        "shell",
        "bash",
        "edit",
        "websearch",
        "engram-media_media_play_browser_audio",
        "engram-media_music_explore_style",
        "engram-media_music_find_similar",
        "engram-media_messengers_list",
        "engram-media_cast_browser_start",
    ] {
        assert_eq!(
            eval_opencode_permission_effect(voice_rules, denied),
            "deny",
            "engram_voice must deny {denied}"
        );
    }
    for allowed in [
        "engram-tasks_task_spawn",
        "engram-tasks_task_list",
        "engram-tasks_task_status",
        "engram-tasks_task_steer",
        "engram-tasks_task_cancel",
        "engram-tasks_phone_notify",
        "engram-tasks_calendar_list",
        "engram-tasks_calendar_create",
        "engram-tasks_calendar_update",
        "engram-tasks_calendar_delete",
        "engram-memory_memory_search",
        "engram-memory_memory_upsert",
        "engram-media_media_control",
        "engram-media_media_now_playing",
        "engram-media_media_search_and_play",
        "engram-media_media_play_url",
        "engram-media_cast_list_devices",
        "engram-media_cast_browser_stop",
    ] {
        assert_eq!(
            eval_opencode_permission_effect(voice_rules, allowed),
            "allow",
            "engram_voice must allow {allowed}"
        );
    }

    // engram_worker permissions: allows * (shell, browser audio, etc.) and denies websearch
    assert_eq!(
        doc["agents"]["engram_worker"]["model"],
        "qwen/qwen3.8-omni-flash#low"
    );
    let worker_system = doc["agents"]["engram_worker"]["system"]
        .as_str()
        .expect("engram_worker system prompt");
    assert!(
        !worker_system.is_empty(),
        "engram_worker must define a lean system prompt to override OpenCode's default build prompt"
    );
    assert!(worker_system.contains("media_play_browser_audio"));
    assert!(worker_system.contains("agent-browser"));
    assert!(worker_system.contains("noVNC"));
    assert!(
        engram_core::opencode::task_manager::WORKER_INSTRUCTIONS.contains("agent-browser"),
        "WORKER_INSTRUCTIONS must mandate agent-browser on the shared browser"
    );
    assert!(
        !worker_system.to_ascii_lowercase().contains("software engineer"),
        "engram_worker system prompt must not contain coding-harness bloat"
    );
    let worker_rules = doc["agents"]["engram_worker"]["permissions"]
        .as_array()
        .expect("worker permissions array");
    assert_eq!(eval_opencode_permission_effect(worker_rules, "shell"), "allow");
    assert_eq!(
        eval_opencode_permission_effect(worker_rules, "engram-media_media_play_browser_audio"),
        "allow"
    );
    assert_eq!(
        eval_opencode_permission_effect(worker_rules, "websearch"),
        "deny"
    );
    assert_eq!(
        eval_opencode_permission_effect(worker_rules, "webfetch"),
        "allow"
    );

    // engram_consolidator: hidden tool-free agent on -notools model without voice system prompt
    let consolidator = &doc["agents"]["engram_consolidator"];
    assert_eq!(consolidator["hidden"], true);
    assert_eq!(consolidator["model"], "qwen/qwen3.8-omni-flash-notools");
    assert!(consolidator.get("system").is_none());
    let consolidator_rules = consolidator["permissions"]
        .as_array()
        .expect("consolidator permissions array");
    assert_eq!(eval_opencode_permission_effect(consolidator_rules, "shell"), "deny");
    assert_eq!(
        eval_opencode_permission_effect(consolidator_rules, "engram-memory_memory_search"),
        "deny"
    );

    // 2. Custom efforts + read-only permission mode (legacy interactive_effort=low still leaves
    //    front_effort=none unless OPENCODE_FRONT_EFFORT is explicitly set; brain_effort falls back
    //    to OPENCODE_BACKGROUND_EFFORT).
    let custom_env = HashMap::from([
        ("OPENCODE_WORKSPACE_ID".to_string(), "ws-acc".to_string()),
        ("OPENCODE_INTERACTIVE_EFFORT".to_string(), "low".to_string()),
        ("OPENCODE_BACKGROUND_EFFORT".to_string(), "medium".to_string()),
        ("OPENCODE_PERMISSION_MODE".to_string(), "read-only".to_string()),
    ]);
    let custom_cfg = AppConfig::load_from_map(&custom_env);
    assert_eq!(custom_cfg.opencode.front_effort, "none");
    assert_eq!(custom_cfg.opencode.brain_effort, "medium");
    assert!(render_opencode_config_json(&custom_cfg.opencode, &out, &custom_env).unwrap());
    let custom_raw = std::fs::read_to_string(&out).unwrap();
    assert!(!custom_raw.contains("mcp.use"), "read-only config must not use legacy mcp.use");
    let custom_doc: Value = serde_json::from_str(&custom_raw).unwrap();
    assert_eq!(
        custom_doc["providers"]["qwen"]["models"]["qwen3.8-omni-flash"]["body"]["enable_thinking"],
        true
    );
    assert_eq!(
        custom_doc["agents"]["engram_voice"]["model"],
        "qwen/qwen3.8-omni-flash#none"
    );
    assert_eq!(
        custom_doc["agents"]["engram_worker"]["model"],
        "qwen/qwen3.8-omni-flash#medium"
    );
    let ro_voice_rules = custom_doc["agents"]["engram_voice"]["permissions"]
        .as_array()
        .expect("read-only voice permissions");
    assert_eq!(
        eval_opencode_permission_effect(ro_voice_rules, "engram-tasks_task_spawn"),
        "deny"
    );
    assert_eq!(
        eval_opencode_permission_effect(ro_voice_rules, "engram-media_media_control"),
        "deny"
    );
    assert_eq!(
        eval_opencode_permission_effect(ro_voice_rules, "engram-memory_memory_upsert"),
        "deny"
    );
    assert_eq!(
        eval_opencode_permission_effect(ro_voice_rules, "engram-memory_memory_link"),
        "deny"
    );
    assert_eq!(
        eval_opencode_permission_effect(ro_voice_rules, "engram-memory_memory_search"),
        "allow"
    );
    assert_eq!(
        eval_opencode_permission_effect(ro_voice_rules, "engram-memory_memory_get_node"),
        "allow"
    );
    assert_eq!(
        eval_opencode_permission_effect(ro_voice_rules, "engram-tasks_task_status"),
        "allow"
    );
    assert_eq!(
        eval_opencode_permission_effect(ro_voice_rules, "engram-tasks_calendar_list"),
        "allow"
    );
    assert_eq!(
        eval_opencode_permission_effect(ro_voice_rules, "engram-tasks_calendar_create"),
        "deny"
    );
    assert_eq!(
        eval_opencode_permission_effect(ro_voice_rules, "engram-media_media_now_playing"),
        "allow"
    );
    let ro_worker_rules = custom_doc["agents"]["engram_worker"]["permissions"]
        .as_array()
        .expect("read-only worker permissions");
    assert_eq!(
        eval_opencode_permission_effect(ro_worker_rules, "engram-memory_memory_search"),
        "allow"
    );
    assert_eq!(
        eval_opencode_permission_effect(ro_worker_rules, "engram-memory_memory_get_node"),
        "allow"
    );
    assert_eq!(
        eval_opencode_permission_effect(ro_worker_rules, "engram-memory_memory_upsert"),
        "deny"
    );
    assert_eq!(
        eval_opencode_permission_effect(ro_worker_rules, "engram-memory_memory_link"),
        "deny"
    );
    assert_eq!(
        eval_opencode_permission_effect(ro_worker_rules, "engram-tasks_calendar_list"),
        "allow"
    );
    assert_eq!(
        eval_opencode_permission_effect(ro_worker_rules, "engram-tasks_calendar_create"),
        "deny"
    );
    assert_eq!(
        eval_opencode_permission_effect(ro_worker_rules, "engram-tasks_calendar_update"),
        "deny"
    );
    assert_eq!(
        eval_opencode_permission_effect(ro_worker_rules, "engram-tasks_calendar_delete"),
        "deny"
    );

    // 3. ask permission mode uses <server>_* rules (no legacy mcp.use)
    let ask_env = HashMap::from([
        ("OPENCODE_WORKSPACE_ID".to_string(), "ws-acc".to_string()),
        ("OPENCODE_PERMISSION_MODE".to_string(), "ask".to_string()),
    ]);
    let ask_cfg = AppConfig::load_from_map(&ask_env);
    assert!(render_opencode_config_json(&ask_cfg.opencode, &out, &ask_env).unwrap());
    let ask_raw = std::fs::read_to_string(&out).unwrap();
    assert!(!ask_raw.contains("mcp.use"), "ask config must not use legacy mcp.use");
    let ask_doc: Value = serde_json::from_str(&ask_raw).unwrap();
    let ask_worker_rules = ask_doc["agents"]["engram_worker"]["permissions"]
        .as_array()
        .expect("ask worker permissions");
    assert_eq!(eval_opencode_permission_effect(ask_worker_rules, "shell"), "ask");
    assert_eq!(
        eval_opencode_permission_effect(ask_worker_rules, "engram-media_media_play_browser_audio"),
        "allow"
    );
    assert_eq!(
        eval_opencode_permission_effect(ask_worker_rules, "engram-tasks_task_spawn"),
        "allow"
    );
    assert_eq!(
        eval_opencode_permission_effect(ask_worker_rules, "engram-tasks_calendar_create"),
        "allow"
    );
    assert_eq!(
        eval_opencode_permission_effect(ask_worker_rules, "engram-memory_memory_upsert"),
        "allow"
    );
    assert_eq!(eval_opencode_permission_effect(ask_worker_rules, "websearch"), "deny");
    assert_eq!(eval_opencode_permission_effect(ask_worker_rules, "webfetch"), "allow");
}

#[tokio::test]
async fn test_acceptance_http_dialogue_interrupt_preserves_workers_and_thread() {
    use engram_core::db::{ConversationDb, NewThread};

    let tmp = tempfile::TempDir::new().unwrap();
    let db = Arc::new(ConversationDb::open(tmp.path().join("engram.db")).unwrap());
    let initial_thread = db
        .create_thread(NewThread::new(chrono::Utc::now().timestamp_millis()))
        .await
        .unwrap();

    let env = HashMap::from([
        ("ENGRAM_HOST".to_string(), "127.0.0.1".to_string()),
        ("ENGRAM_TTS_HTTP_PORT".to_string(), "0".to_string()),
        ("ENGRAM_ADMIN_HOST".to_string(), "127.0.0.1".to_string()),
        ("ENGRAM_ADMIN_HTTP_PORT".to_string(), "0".to_string()),
        ("ENGRAM_ADMIN_TOKEN".to_string(), "tok-interrupt-secret".to_string()),
    ]);
    let cfg = AppConfig::load_from_map(&env);

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    assert!(opencode.start().await.unwrap());

    let task_mgr = BackgroundTaskManager::new(Arc::clone(&opencode), store.clone(), None).await;
    let server = EngramHttpServer::new(cfg.clone(), store.clone());
    let fsm = DialogueFsm::new(
        cfg.dialogue.clone(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        SpyStation::new(Duration::ZERO),
        server.clips(),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.configure_db(Arc::clone(&db)).await;
    fsm.set_task_manager(Arc::clone(&task_mgr));
    server.set_dialogue_fsm(Arc::clone(&fsm)).await;
    server.set_task_manager(Arc::clone(&task_mgr)).await;
    server.start().await.unwrap();

    let base = format!("http://127.0.0.1:{}", server.admin_bound_port());
    let client = reqwest::Client::new();

    // 1. Auth and demo-mode guards
    let unauth = client
        .post(format!("{base}/api/dialogue/interrupt"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    let demo_resp = client
        .post(format!("{base}/api/dialogue/interrupt?demo=degraded"))
        .bearer_auth("tok-interrupt-secret")
        .send()
        .await
        .unwrap();
    assert_eq!(demo_resp.status(), reqwest::StatusCode::CONFLICT);

    // 2. Start an active voice_main turn (Thinking) AND a running BackgroundTaskManager worker
    fsm.handle_text_message("Объясни квантовую запутанность", false)
        .await
        .unwrap();
    assert_eq!(fsm.state(), FsmState::Thinking);
    let voice_sid = fsm
        .voice_thread_id()
        .await
        .expect("voice_main session must exist");
    assert!(store.active_turn_snapshot().is_some());

    let spawned = task_mgr
        .spawn("Долгая задача", "Собери сводку в фоне", None)
        .await;
    assert_eq!(spawned["ok"], true);
    let worker_task_id = spawned["task_id"].as_str().unwrap().to_string();

    // Wait until the worker's OpenCode session is created (using agent=engram_worker)
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let created_worker = transport.sent.lock().await.iter().any(|m| {
            m.get("method").and_then(|v| v.as_str()) == Some("session/create")
                && m.pointer("/params/agent").and_then(|v| v.as_str()) == Some("engram_worker")
        });
        if created_worker {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for engram_worker session/create"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 3. POST /api/dialogue/interrupt aborts ONLY voice_main, preserves workers and voice_main thread
    let resp = client
        .post(format!("{base}/api/dialogue/interrupt"))
        .bearer_auth("tok-interrupt-secret")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(resp.headers()["cache-control"], "no-store");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["interrupted"], true);

    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(store.active_turn_snapshot().is_none());
    // voice_main session and SQLite thread must NOT be rotated
    assert_eq!(fsm.voice_thread_id().await.as_deref(), Some(voice_sid.as_str()));
    assert_eq!(
        db.get_active_thread().await.unwrap().unwrap().id,
        initial_thread.id
    );
    // Worker must still be running and must NOT have received session/interrupt
    let worker_status = task_mgr.get_status(&worker_task_id).await;
    assert_eq!(worker_status["status"], "running");
    {
        let sent = transport.sent.lock().await;
        let interrupts: Vec<&str> = sent
            .iter()
            .filter(|m| m.get("method").and_then(|v| v.as_str()) == Some("session/interrupt"))
            .filter_map(|m| m.pointer("/params/sessionId").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(interrupts, vec![voice_sid.as_str()]);
    }

    // 4. Calling /api/dialogue/interrupt again when already Idle returns interrupted=false
    let resp2: Value = client
        .post(format!("{base}/api/dialogue/interrupt"))
        .bearer_auth("tok-interrupt-secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resp2["ok"], true);
    assert_eq!(resp2["interrupted"], false);

    task_mgr.stop_all().await;
    server.stop().await;
    opencode.stop().await;
}

#[tokio::test]
async fn test_acceptance_active_tasks_prompt_injection_status_enrichment_and_silent_media() {
    use engram_core::db::{ConversationDb, NewThread};

    let tmp = tempfile::TempDir::new().unwrap();
    let db = Arc::new(ConversationDb::open(tmp.path().join("engram.db")).unwrap());
    let active_thr = db
        .create_thread(NewThread::new(chrono::Utc::now().timestamp_millis()))
        .await
        .unwrap();

    let mut cfg = AppConfig::default();
    cfg.server.host = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.admin_host = "127.0.0.1".into();
    cfg.server.admin_port = 0;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    assert!(opencode.start().await.unwrap());

    let notified: Arc<std::sync::Mutex<Vec<(String, String)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let notified_cb = Arc::clone(&notified);
    let task_mgr = BackgroundTaskManager::new(
        Arc::clone(&opencode),
        store.clone(),
        Some(Arc::new(move |tid, _title, status, _summary| {
            notified_cb
                .lock()
                .unwrap()
                .push((tid.to_string(), status.to_string()));
        })),
    )
    .await;

    let server = EngramHttpServer::new(cfg.clone(), store.clone());
    let fsm = DialogueFsm::new(
        cfg.dialogue.clone(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        SpyStation::new(Duration::ZERO),
        server.clips(),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.configure_db(Arc::clone(&db)).await;
    fsm.set_task_manager(Arc::clone(&task_mgr));
    server.set_dialogue_fsm(Arc::clone(&fsm)).await;
    server.set_task_manager(Arc::clone(&task_mgr)).await;
    server.start().await.unwrap();

    let base = format!("http://127.0.0.1:{}", server.admin_bound_port());
    let client = reqwest::Client::new();

    // 1. With 0 active tasks, no [ACTIVE_TASKS] header is injected into voice_main prompt
    fsm.handle_text_message("Привет, как дела?", false)
        .await
        .unwrap();
    let voice_sid = fsm.voice_thread_id().await.unwrap();
    {
        let sent = transport.sent.lock().await;
        let voice_create = sent
            .iter()
            .find(|m| {
                m.get("method").and_then(|v| v.as_str()) == Some("session/create")
                    && m.pointer("/params/title").and_then(|v| v.as_str()) == Some("voice_main")
            })
            .expect("voice_main session/create");
        assert_eq!(voice_create["params"]["agent"], "engram_voice");

        let prompt1 = sent
            .iter()
            .find(|m| {
                m.get("method").and_then(|v| v.as_str()) == Some("session/prompt")
                    && m.pointer("/params/sessionId").and_then(|v| v.as_str())
                        == Some(voice_sid.as_str())
            })
            .expect("first voice prompt");
        assert_eq!(prompt1["params"]["text"], "Привет, как дела?");
    }
    transport.emit_completed(&voice_sid, "trn_1", None).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // 2. Spawn a media worker and feed >8 steps and >600 bytes of output -> verify HTTP GET /api/tasks/{id}
    let media_spawn = task_mgr
        .spawn(
            "Включить YouTube Music",
            "Открой YouTube Music и вызови media_play_browser_audio(action=\"start\")",
            None,
        )
        .await;
    let media_tid = media_spawn["task_id"].as_str().unwrap().to_string();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let media_sid = loop {
        let maybe_sid = {
            let sent = transport.sent.lock().await;
            sent.iter()
                .find(|m| {
                    m.get("method").and_then(|v| v.as_str()) == Some("session/prompt")
                        && m.pointer("/params/sessionId").and_then(|v| v.as_str())
                            != Some(voice_sid.as_str())
                })
                .and_then(|m| m.pointer("/params/sessionId").and_then(|v| v.as_str()))
                .map(ToString::to_string)
        };
        if let Some(sid) = maybe_sid {
            break sid;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for worker prompt");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };

    for i in 0..10 {
        transport
            .emit_sse(
                "session.tool.called",
                json!({
                    "type": "session.tool.called",
                    "properties": {
                        "sessionID": media_sid,
                        "id": format!("call-{i}"),
                        "name": if i == 9 { "engram-media_media_play_browser_audio" } else { "shell" },
                        "input": { "command": format!("step-{i}") }
                    }
                }),
            )
            .await;
    }
    let long_output = "A".repeat(750);
    transport.emit_delta(&media_sid, "trn_2", &long_output).await;
    tokio::time::sleep(Duration::from_millis(60)).await;

    let status_resp: Value = client
        .get(format!("{base}/api/tasks/{media_tid}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status_resp["ok"], true);
    assert!(status_resp["current_step"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(
        status_resp["steps"].as_array().unwrap().len(),
        8,
        "get_status must cap steps to latest 8"
    );
    assert!(
        status_resp["output_tail"].as_str().unwrap().len() <= 600,
        "get_status must cap output_tail to 600 bytes"
    );
    assert!(status_resp["elapsed_sec"].as_u64().is_some());

    // 3. Turn 2 while worker is active: [ACTIVE_TASKS] injected into LLM prompt, NOT into SQLite/transcript
    fsm.handle_text_message("Что с музыкой?", false)
        .await
        .unwrap();
    {
        let sent = transport.sent.lock().await;
        let last_voice_prompt = sent
            .iter()
            .rev()
            .find(|m| {
                m.get("method").and_then(|v| v.as_str()) == Some("session/prompt")
                    && m.pointer("/params/sessionId").and_then(|v| v.as_str())
                        == Some(voice_sid.as_str())
            })
            .expect("second voice prompt");
        let sent_text = last_voice_prompt["params"]["text"].as_str().unwrap();
        assert!(sent_text.starts_with("[ACTIVE_TASKS]\n"));
        assert!(sent_text.contains(&media_tid));
        assert!(sent_text.contains("status=running"));
        assert!(sent_text.ends_with("[/ACTIVE_TASKS]\n\nЧто с музыкой?"));
    }

    // Verify clean user message in both SQLite and live transcript
    let db_msgs = db
        .list_thread_messages(&active_thr.id, None, 20)
        .await
        .unwrap()
        .messages;
    let stored_user = db_msgs
        .iter()
        .rev()
        .find(|m| m.message.role == "user")
        .expect("persisted user message");
    assert_eq!(stored_user.message.content, "Что с музыкой?");
    assert!(!stored_user.message.content.contains("[ACTIVE_TASKS]"));

    let snap = store.snapshot(None, None, false);
    let transcript = snap["dialogue"]["transcript"].as_array().unwrap();
    assert!(transcript
        .iter()
        .any(|e| e["role"] == "user" && e["text"] == "Что с музыкой?"));
    assert!(!transcript
        .iter()
        .any(|e| e["text"].as_str().unwrap_or("").contains("[ACTIVE_TASKS]")));

    // 4. Complete media worker while playback is audible -> silent; non-media worker -> spoken
    store.update_media(|m| {
        m.browser_streaming = true;
        m.playback_state = "playing".to_string();
    });
    transport.emit_completed(&media_sid, "trn_w1", None).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        notified.lock().unwrap().is_empty(),
        "successful media worker must be silenced when Station 2 audio is audible"
    );

    let non_media_spawn = task_mgr
        .spawn("Проверка погоды", "Узнай прогноз на завтра", None)
        .await;
    let non_media_tid = non_media_spawn["task_id"].as_str().unwrap().to_string();
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(2);
    let non_media_sid = loop {
        let maybe_sid = {
            let sent = transport.sent.lock().await;
            sent.iter()
                .rev()
                .find(|m| {
                    m.get("method").and_then(|v| v.as_str()) == Some("session/prompt")
                        && m.pointer("/params/sessionId").and_then(|v| v.as_str())
                            != Some(voice_sid.as_str())
                        && m.pointer("/params/text")
                            .and_then(|v| v.as_str())
                            .is_some_and(|t| t.contains("Узнай прогноз на завтра"))
                })
                .and_then(|m| m.pointer("/params/sessionId").and_then(|v| v.as_str()))
                .map(ToString::to_string)
        };
        if let Some(sid) = maybe_sid {
            break sid;
        }
        assert!(tokio::time::Instant::now() < deadline2);
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    transport.emit_completed(&non_media_sid, "trn_w2", None).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        notified.lock().unwrap().as_slice(),
        &[(non_media_tid, "completed".to_string())]
    );

    task_mgr.stop_all().await;
    server.stop().await;
    opencode.stop().await;
}

#[tokio::test]
async fn test_opencode_v267_assistant_message_id_streaming_and_tool_calls_not_dropped() {
    use engram_core::db::{ConversationDb, NewThread};

    let tmp = tempfile::TempDir::new().unwrap();
    let db = Arc::new(ConversationDb::open(tmp.path().join("engram.db")).unwrap());
    let active_thr = db
        .create_thread(NewThread::new(chrono::Utc::now().timestamp_millis()))
        .await
        .unwrap();

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    assert!(opencode.start().await.unwrap());

    let station = SpyStation::new(Duration::from_millis(120));
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.configure_db(Arc::clone(&db)).await;

    // POST /api/session/{id}/prompt returns user messageID ("trn_1"), while OpenCode v2.6.7 SSE
    // events carry distinct assistant messageIDs ("msg_asst_step1", "msg_asst_step2").
    fsm.handle_wake_or_start(true).await;
    fsm.handle_transcribed_text("Проверь статус и расскажи новости")
        .await;
    let voice_sid = fsm.voice_thread_id().await.expect("voice session created");
    assert_eq!(fsm.active_turn_id().await.as_deref(), Some("trn_1"));

    transport
        .emit_sse(
            "session.reasoning.delta",
            json!({
                "type": "session.reasoning.delta",
                "properties": {
                    "sessionID": voice_sid,
                    "messageID": "msg_asst_step1",
                    "delta": "Проверяю задачу."
                }
            }),
        )
        .await;
    transport
        .emit_sse(
            "session.tool.called",
            json!({
                "type": "session.tool.called",
                "properties": {
                    "sessionID": voice_sid,
                    "messageID": "msg_asst_step1",
                    "id": "call_v267_1",
                    "name": "engram-tasks_task_list",
                    "input": { "include_completed": false }
                }
            }),
        )
        .await;
    transport
        .emit_sse(
            "session.tool.success",
            json!({
                "type": "session.tool.success",
                "properties": {
                    "sessionID": voice_sid,
                    "messageID": "msg_asst_step1",
                    "id": "call_v267_1",
                    "name": "engram-tasks_task_list",
                    "output": "{\"tasks\":[]}"
                }
            }),
        )
        .await;

    // Stream text delta under a DIFFERENT assistant messageID BEFORE session.idle.
    transport
        .emit_sse(
            "session.text.delta",
            json!({
                "type": "session.text.delta",
                "properties": {
                    "sessionID": voice_sid,
                    "messageID": "msg_asst_step2",
                    "delta": "[[D:END]] Все задачи выполнены, новости готовы для вас. "
                }
            }),
        )
        .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let chunks_pushed = publisher.seq.load(Ordering::SeqCst) > 0;
        let active_partial = store
            .active_turn_snapshot()
            .map(|t| t.partial_reply)
            .unwrap_or_default();
        if chunks_pushed && active_partial.contains("Все задачи выполнены") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "streaming delta with assistant messageID != user messageID must start TTS before session.idle"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Complete turn with session.idle (no messageID -> finalize_turn falls back to prompt user ID).
    transport
        .emit_sse(
            "session.idle",
            json!({
                "type": "session.idle",
                "properties": { "sessionID": voice_sid }
            }),
        )
        .await;
    let done_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if fsm.state() == FsmState::Idle {
            break;
        }
        assert!(tokio::time::Instant::now() < done_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let msgs = db
        .list_thread_messages(&active_thr.id, None, 20)
        .await
        .unwrap()
        .messages;
    let asst = msgs
        .iter()
        .find(|m| m.message.role == "assistant")
        .expect("assistant message persisted");
    assert!(asst.message.content.contains("Все задачи выполнены"));
    assert_eq!(
        asst.tool_calls.len(),
        1,
        "tool_calls with assistant messageID must be persisted and attached to assistant message"
    );
    assert_eq!(asst.tool_calls[0].name, "engram-tasks_task_list");
    assert_eq!(asst.tool_calls[0].status, "completed");

    opencode.stop().await;
}

#[tokio::test]
async fn test_voice_front_single_pass_speak_and_async_delegate_persists_db_and_releases_station() {
    use engram_core::db::{ConversationDb, NewThread};
    use engram_core::opencode::voice_front::{
        FrontToolCall, FrontToolFunction, MockFrontResponse, MockVoiceFrontBackend,
        VoiceFrontBackend, VoiceFrontClient,
    };

    let tmp = tempfile::TempDir::new().unwrap();
    let db = Arc::new(ConversationDb::open(tmp.path().join("engram.db")).unwrap());
    let active_thr = db
        .create_thread(NewThread::new(chrono::Utc::now().timestamp_millis()))
        .await
        .unwrap();

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    assert!(opencode.start().await.unwrap());

    let task_mgr = BackgroundTaskManager::new(Arc::clone(&opencode), store.clone(), None).await;
    let mock_vf = MockVoiceFrontBackend::new(vec![
        MockFrontResponse::text_and_tools(
            vec!["[[D:CONT]] Сейчас открою Нью-Йорк Таймс и посмотрю главное. "],
            vec![FrontToolCall {
                id: "vf_del_1".to_string(),
                kind: "function".to_string(),
                function: FrontToolFunction {
                    name: "delegate_to_brain".to_string(),
                    arguments: r#"{"goal":"Открыть NYT и собрать главные новости","mode":"new"}"#
                        .to_string(),
                },
            }],
        ),
        MockFrontResponse::text_chunks(["[[D:CONT]] Уже открываю сайт, скоро расскажу."]),
    ]);
    let vf_client = Arc::new(VoiceFrontClient::new(
        Arc::clone(&mock_vf) as Arc<dyn VoiceFrontBackend>,
        Arc::new(OpenCodeConfig::default),
    ));
    vf_client.set_task_manager(Arc::clone(&task_mgr));

    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.configure_db(Arc::clone(&db)).await;
    fsm.set_task_manager(Arc::clone(&task_mgr));
    fsm.set_voice_front(Arc::clone(&vf_client));

    // Turn 1: voice utterance triggers single-pass speak + async delegate_to_brain.
    // On Station voice_local with no audible media, delegation ack opens a short ~3.0s FollowUp
    // window before releasing the Station back to Idle.
    fsm.handle_wake_or_start(true).await;
    fsm.handle_transcribed_text("Открой NYT и посмотри главные новости")
        .await;

    let fu_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let has_asst_in_db = db
            .list_thread_messages(&active_thr.id, None, 20)
            .await
            .map(|p| p.messages.iter().any(|m| m.message.role == "assistant"))
            .unwrap_or(false);
        if fsm.state() == FsmState::FollowUp
            && !station.announces.lock().await.is_empty()
            && has_asst_in_db
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < fu_deadline,
            "single-pass delegation must speak ack, persist assistant msg, and open short post-delegation FollowUp (state={:?})",
            fsm.state()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let idle_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if fsm.state() == FsmState::Idle {
            break;
        }
        assert!(
            tokio::time::Instant::now() < idle_deadline,
            "post-delegation 3.0s FollowUp window must expire back to Idle (state={:?})",
            fsm.state()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(
        mock_vf.request_count().await,
        1,
        "single-pass speak + delegate_to_brain must make exactly 1 LLM call"
    );
    assert!(
        station.run_ends.load(Ordering::SeqCst) >= 1,
        "Station 2 must receive send_run_end() after post-delegation FollowUp expires"
    );
    assert!(
        publisher.seq.load(Ordering::SeqCst) > 0,
        "streaming spoken text must reach TTS"
    );

    // Wait until BackgroundTaskManager spawns the engram_worker session in OpenCode.
    let worker_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let has_worker = transport.sent.lock().await.iter().any(|m| {
            m.get("method").and_then(|v| v.as_str()) == Some("session/create")
                && m.pointer("/params/agent").and_then(|v| v.as_str()) == Some("engram_worker")
        });
        if has_worker {
            break;
        }
        assert!(tokio::time::Instant::now() < worker_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Verify clean SQLite persistence of user, assistant, and delegate_to_brain tool_call.
    let msgs = db
        .list_thread_messages(&active_thr.id, None, 20)
        .await
        .unwrap()
        .messages;
    assert!(msgs
        .iter()
        .any(|m| m.message.role == "user" && m.message.content.contains("Открой NYT")));
    let asst = msgs
        .iter()
        .find(|m| m.message.role == "assistant")
        .expect("assistant ack persisted");
    assert!(asst.message.content.contains("Нью-Йорк Таймс"));
    assert_eq!(asst.tool_calls.len(), 1);
    assert_eq!(asst.tool_calls[0].name, "delegate_to_brain");
    assert_eq!(asst.tool_calls[0].status, "completed");

    // Turn 2 (silent web chat): verifies recent engram.db history + [ACTIVE_WORK] are included.
    fsm.handle_text_message("Ну как там?", false).await.unwrap();
    let t2_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if fsm.state() == FsmState::Idle && mock_vf.request_count().await == 2 {
            break;
        }
        assert!(tokio::time::Instant::now() < t2_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let reqs = mock_vf.requests.lock().await;
    let req2 = &reqs[1];
    assert_eq!(req2.effort, "none");
    let sys2 = req2.messages[0].content.as_deref().unwrap();
    assert!(
        sys2.contains("[ACTIVE_WORK]"),
        "active worker must appear in [ACTIVE_WORK] block"
    );
    assert!(
        req2.messages.iter().any(|m| {
            m.role == "assistant"
                && m.content.as_deref().is_some_and(|c| {
                    c.contains("Нью-Йорк Таймс") && c.contains("[tool: delegate_to_brain]")
                })
        }),
        "recent engram.db assistant turn must be included in VoiceFront history with tool tag"
    );

    task_mgr.stop_all().await;
    opencode.stop().await;
}
#[tokio::test]
async fn test_voice_front_interrupt_cancels_stream_without_stopping_background_workers() {
    use engram_core::opencode::voice_front::{
        MockFrontResponse, MockVoiceFrontBackend, VoiceFrontBackend, VoiceFrontClient,
    };

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    assert!(opencode.start().await.unwrap());

    let task_mgr = BackgroundTaskManager::new(Arc::clone(&opencode), store.clone(), None).await;
    let spawned = task_mgr
        .spawn("Долгий поиск", "Найди информацию в фоне", None)
        .await;
    let worker_tid = spawned["task_id"].as_str().unwrap().to_string();

    let mut slow_resp = MockFrontResponse::text_chunks([
        "[[D:CONT]] Первая часть ответа. ",
        "Вторая часть ответа после задержки.",
    ]);
    slow_resp.chunk_delay = Duration::from_secs(2);
    let mock_vf = MockVoiceFrontBackend::new(vec![slow_resp]);
    let vf_client = Arc::new(VoiceFrontClient::new(
        Arc::clone(&mock_vf) as Arc<dyn VoiceFrontBackend>,
        Arc::new(OpenCodeConfig::default),
    ));
    vf_client.set_task_manager(Arc::clone(&task_mgr));

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.set_task_manager(Arc::clone(&task_mgr));
    fsm.set_voice_front(vf_client);

    fsm.handle_text_message("Расскажи длинную историю", false)
        .await
        .unwrap();
    assert_eq!(fsm.state(), FsmState::Thinking);

    // Interrupt active VoiceFront turn while SSE is in-flight.
    assert!(fsm.interrupt_active_turn().await);
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(store.active_turn_snapshot().is_none());

    // Running background worker must remain completely untouched.
    let status = task_mgr.get_status(&worker_tid).await;
    assert_eq!(status["status"], "running");
    assert!(
        !transport
            .sent
            .lock()
            .await
            .iter()
            .any(|m| m.get("method").and_then(|v| v.as_str()) == Some("session/interrupt")),
        "interrupting VoiceFront must NOT interrupt OpenCode background workers"
    );

    task_mgr.stop_all().await;
    opencode.stop().await;
}

#[tokio::test]
async fn test_gentle_notification_queue_delivers_single_completion_promptly_not_12s() {
    let fsm_state = Arc::new(std::sync::Mutex::new(FsmState::Idle));
    let idle_since = Arc::new(std::sync::Mutex::new(Instant::now()));
    let siblings_running = Arc::new(AtomicBool::new(false));

    let st_ref = Arc::clone(&fsm_state);
    let idle_ref = Arc::clone(&idle_since);
    let sib_ref = Arc::clone(&siblings_running);
    let notif = GentleNotificationQueue::new(
        Arc::new(move || *st_ref.lock().unwrap()),
        Arc::new(move || *idle_ref.lock().unwrap()),
        Arc::new(|_| Box::pin(async { true })),
        1.5,
        12.0,
        8,
    )
    .with_active_siblings(Arc::new(move || sib_ref.load(Ordering::SeqCst)));

    let t0 = Instant::now();
    *idle_since.lock().unwrap() = t0;
    notif.enqueue("w1", "Новости NYT", "completed", "Три главные новости дня.");

    // At 0.5 s idle (< 1.5 s quiet grace) -> not ready yet
    assert!(notif.pop_ready_batch(Some(t0 + Duration::from_millis(500))).is_empty());

    // At 1.6 s idle (0 sibling tasks running) -> delivered IMMEDIATELY without waiting 12 s!
    let batch = notif.pop_ready_batch(Some(t0 + Duration::from_millis(1600)));
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].task_id, "w1");
    assert_eq!(batch[0].summary, "Три главные новости дня.");

    // When a sibling task IS still running -> brief coalescing (<= 3 s, NOT 12 s)
    siblings_running.store(true, Ordering::SeqCst);
    *idle_since.lock().unwrap() = t0 - Duration::from_secs(10);
    notif.enqueue("w2", "Задача 2", "completed", "Итог 2");
    assert!(
        notif.pop_ready_batch(Some(Instant::now() + Duration::from_millis(500))).is_empty(),
        "should briefly coalesce when sibling worker is running"
    );
    let coalesced = notif.pop_ready_batch(Some(Instant::now() + Duration::from_millis(3100)));
    assert_eq!(coalesced.len(), 1);
    assert_eq!(coalesced[0].task_id, "w2");
}

#[tokio::test]
async fn test_phase3_narration_1500_chars_inline_steps_reasoning_zero_task_event_spam_and_ask_user_followup() {
    use engram_core::db::{ConversationDb, NewThread};
    use engram_core::opencode::voice_front::{
        MockFrontResponse, MockVoiceFrontBackend, VoiceFrontBackend, VoiceFrontClient,
    };

    let tmp = tempfile::TempDir::new().unwrap();
    let db = Arc::new(ConversationDb::open(tmp.path().join("engram.db")).unwrap());
    let active_thr = db
        .create_thread(NewThread::new(chrono::Utc::now().timestamp_millis()))
        .await
        .unwrap();

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    assert!(opencode.start().await.unwrap());

    let task_mgr = BackgroundTaskManager::new(Arc::clone(&opencode), store.clone(), None).await;
    task_mgr.set_db(Arc::clone(&db));

    let mock_vf = MockVoiceFrontBackend::new(vec![
        MockFrontResponse::text_chunks([
            "[[D:END]] В Нью-Йорк Таймс сегодня три главные новости: миссия на Марс, саммит по климату и отчёт по ИИ.",
        ]),
        MockFrontResponse::text_chunks([
            "[[D:ASK]] На SoundCloud просит вход в аккаунт. Включить без входа или подождать авторизацию?",
        ]),
    ]);
    let vf_client = Arc::new(VoiceFrontClient::new(
        Arc::clone(&mock_vf) as Arc<dyn VoiceFrontBackend>,
        Arc::new(OpenCodeConfig::default),
    ));
    vf_client.set_task_manager(Arc::clone(&task_mgr));

    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.configure_db(Arc::clone(&db)).await;
    fsm.set_task_manager(Arc::clone(&task_mgr));
    fsm.set_voice_front(Arc::clone(&vf_client));

    let fsm_state = Arc::clone(&fsm);
    let fsm_idle = Arc::clone(&fsm);
    let fsm_batch = Arc::clone(&fsm);
    let tm_sib = Arc::clone(&task_mgr);
    let notif = Arc::new(
        GentleNotificationQueue::new_with_target(
            Arc::new(move || fsm_state.state()),
            Arc::new(move || fsm_idle.idle_since()),
            Arc::new(|_, _| Box::pin(async { true })),
            0.0,
            12.0,
            8,
        )
        .with_active_siblings(Arc::new(move || tm_sib.has_active_tasks()))
        .with_batch_deliver(Arc::new(move |items, target| {
            let f = Arc::clone(&fsm_batch);
            Box::pin(async move { f.deliver_background_notification_batch(items, target).await })
        })),
    );
    let notif_cb = Arc::clone(&notif);
    task_mgr
        .set_completion_notify(Arc::new(move |payload| {
            notif_cb.enqueue_completion(payload);
        }))
        .await;

    // 1. Worker produces >1,100-char NYT report, tool step, and >2.5 KB reasoning summary
    let spawned = task_mgr
        .spawn("Новости NYT", "Собери заголовки NYT", None)
        .await;
    let tid1 = spawned["task_id"].as_str().unwrap().to_string();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if transport
            .sent
            .lock()
            .await
            .iter()
            .any(|m| m.get("method").and_then(|v| v.as_str()) == Some("session/prompt"))
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let long_nyt_summary = format!(
        "1. Миссия на Марс стартовала успешно. 2. Саммит по климату принял новое соглашение. 3. Отчёт по ИИ: {}",
        "подробности заголовка ".repeat(50)
    );
    assert!(long_nyt_summary.chars().count() > 1100 && long_nyt_summary.chars().count() < 1500);
    let long_reasoning = "Проверяю главную страницу NYT и отсеиваю баннеры. ".repeat(35);
    assert!(long_reasoning.len() > 2500 && long_reasoning.len() < 8192);

    transport
        .emit_sse(
            "session.tool.called",
            json!({
                "type": "session.tool.called",
                "properties": {
                    "sessionID": "thr_1",
                    "messageID": "msg_w1",
                    "callID": "call_nyt_1",
                    "tool": "agent-browser",
                    "args": { "cmd": "open https://nytimes.com" }
                }
            }),
        )
        .await;
    transport
        .emit_sse(
            "session.reasoning.delta",
            json!({
                "type": "session.reasoning.delta",
                "properties": {
                    "sessionID": "thr_1",
                    "messageID": "msg_w1",
                    "delta": long_reasoning
                }
            }),
        )
        .await;
    transport
        .emit_sse(
            "session.tool.result",
            json!({
                "type": "session.tool.result",
                "properties": {
                    "sessionID": "thr_1",
                    "messageID": "msg_w1",
                    "callID": "call_nyt_1",
                    "tool": "agent-browser",
                    "output": "NYT loaded"
                }
            }),
        )
        .await;
    transport.emit_delta("thr_1", "trn_1", &long_nyt_summary).await;
    transport.emit_completed("thr_1", "trn_1", None).await;

    let q_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if notif.pending_count() == 1 {
            break;
        }
        assert!(tokio::time::Instant::now() < q_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(
        task_mgr.get_status(&tid1).await["summary"].as_str().unwrap(),
        long_nyt_summary.trim()
    );
    assert!(notif.flush_if_ready().await);

    let done_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if fsm.state() == FsmState::Idle && !station.announces.lock().await.is_empty() {
            break;
        }
        assert!(tokio::time::Instant::now() < done_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Verify VoiceFrontClient received the intact >1,100-char [BRAIN_RESULT] summary
    {
        let reqs = mock_vf.requests.lock().await;
        assert_eq!(reqs.len(), 1);
        let user_prompt = reqs[0].messages.last().unwrap().content.as_deref().unwrap();
        assert!(user_prompt.contains("[BRAIN_RESULT"));
        assert!(user_prompt.contains("Отчёт по ИИ:"));
    }

    // Verify engram.db has ONE role="assistant" bubble with inline reasoning_summary & worker steps,
    // consolidate_eligible=true, and ZERO detached system task_event spam!
    let msgs = db
        .list_thread_messages(&active_thr.id, None, 20)
        .await
        .unwrap()
        .messages;
    assert!(
        !msgs.iter().any(|m| m.message.kind.as_deref() == Some("task_event")),
        "detached system task_event spam must be suppressed when VoiceFront narration is active"
    );
    let asst = msgs
        .iter()
        .find(|m| m.message.role == "assistant")
        .expect("narrated assistant bubble persisted");
    assert!(asst.message.content.contains("Нью-Йорк Таймс"));
    assert!(asst.message.consolidate_eligible);
    let persisted_reasoning = asst
        .message
        .reasoning_summary
        .as_deref()
        .expect("worker reasoning_summary attached inline");
    assert!(persisted_reasoning.len() > 2500);
    assert!(
        !asst.tool_calls.is_empty(),
        "worker steps must be attached inline as tool_calls on the narrated assistant message"
    );

    // Also verify live StateStore carries >2.5 KB reasoning_summary (not chopped at 2048!) and steps
    let snap = store.snapshot(None, None, false);
    let live_transcript = snap["dialogue"]["transcript"].as_array().unwrap();
    assert!(!live_transcript.iter().any(|e| e["kind"] == "task_event"));
    let live_asst = live_transcript
        .iter()
        .find(|e| e["role"] == "assistant")
        .expect("live narrated assistant bubble");
    assert!(live_asst["reasoning_summary"].as_str().unwrap().len() > 2500);
    assert!(!live_asst["thinking"].as_array().unwrap().is_empty());

    // 2. [ASK_USER] completion -> narrates question and opens Station 2 FOLLOW_UP mic!
    let _t_ask = task_mgr
        .spawn("SoundCloud вход", "Открой SoundCloud", None)
        .await;
    let ask_prompt_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let prompt_count = transport
            .sent
            .lock()
            .await
            .iter()
            .filter(|m| m.get("method").and_then(|v| v.as_str()) == Some("session/prompt"))
            .count();
        if prompt_count >= 2 {
            break;
        }
        assert!(tokio::time::Instant::now() < ask_prompt_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    transport
        .emit_delta(
            "thr_1",
            "trn_2",
            "[ASK_USER] На SoundCloud требуется вход. Включить без входа?",
        )
        .await;
    transport.emit_completed("thr_1", "trn_2", None).await;

    let q2_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if notif.pending_count() == 1 {
            break;
        }
        assert!(tokio::time::Instant::now() < q2_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(notif.flush_if_ready().await);

    let fu_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if fsm.state() == FsmState::FollowUp && station.announces.lock().await.len() >= 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < fu_deadline,
            "AskUser narration must transition DialogueFsm into FollowUp (state={:?})",
            fsm.state()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let last_ann = station.announces.lock().await.last().cloned().unwrap();
    assert!(
        last_ann.2,
        "AskUser narration must open Station 2 mic with start_conversation=true"
    );
    let reqs = mock_vf.requests.lock().await;
    assert!(reqs[1]
        .messages
        .last()
        .unwrap()
        .content
        .as_deref()
        .unwrap()
        .contains("[ASK_USER"));

    task_mgr.stop_all().await;
    opencode.stop().await;
}

#[tokio::test]
async fn test_phase3_hands_free_background_approval_opens_station_mic_and_resolves_by_voice() {
    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    assert!(opencode.start().await.unwrap());

    let task_mgr = BackgroundTaskManager::new(Arc::clone(&opencode), store.clone(), None).await;
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.set_task_manager(Arc::clone(&task_mgr));

    let tm_req = Arc::clone(&task_mgr);
    let tm_res = Arc::clone(&task_mgr);
    fsm.set_background_approval_hooks(
        Some(Arc::new(move |sid, action, aid| {
            let tm = Arc::clone(&tm_req);
            Box::pin(async move { tm.mark_waiting_approval(&sid, &action, Some(&aid)).await })
        })),
        Some(Arc::new(move |sid, approved| {
            let tm = Arc::clone(&tm_res);
            Box::pin(async move {
                tm.mark_approval_resolved(&sid, approved).await;
            })
        })),
    )
    .await;

    let fsm_state = Arc::clone(&fsm);
    let fsm_idle = Arc::clone(&fsm);
    let fsm_batch = Arc::clone(&fsm);
    let notif = Arc::new(
        GentleNotificationQueue::new_with_target(
            Arc::new(move || fsm_state.state()),
            Arc::new(move || fsm_idle.idle_since()),
            Arc::new(|_, _| Box::pin(async { true })),
            0.0,
            12.0,
            8,
        )
        .with_batch_deliver(Arc::new(move |items, target| {
            let f = Arc::clone(&fsm_batch);
            Box::pin(async move { f.deliver_background_notification_batch(items, target).await })
        })),
    );
    let notif_cb = Arc::clone(&notif);
    task_mgr
        .set_completion_notify(Arc::new(move |payload| {
            notif_cb.enqueue_completion(payload);
        }))
        .await;

    // Launch a worker so session "thr_1" is tracked by BackgroundTaskManager
    let _ = task_mgr
        .spawn("Очистка кэша", "Удали временные файлы", None)
        .await;
    let prompt_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if transport
            .sent
            .lock()
            .await
            .iter()
            .any(|m| m.get("method").and_then(|v| v.as_str()) == Some("session/prompt"))
        {
            break;
        }
        assert!(tokio::time::Instant::now() < prompt_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Trigger permission.asked for the background worker
    let fsm_appr = Arc::clone(&fsm);
    let appr_task = tokio::spawn(async move {
        fsm_appr
            .handle_approval_request(engram_core::opencode::client::OpenCodeApprovalRequest {
                request_id: "perm-1".to_string(),
                session_id: "thr_1".to_string(),
                turn_id: Some("trn_1".to_string()),
                command: "rm -rf /tmp/engram-cache".to_string(),
                reason: "Clean cache".to_string(),
                raw_params: json!({}),
            })
            .await
    });

    let q_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if notif.pending_count() == 1 && store.get_pending_approval().is_some() {
            break;
        }
        assert!(tokio::time::Instant::now() < q_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(notif.flush_if_ready().await);
    assert_eq!(
        fsm.state(),
        FsmState::AwaitingApproval,
        "background approval announcement must transition DialogueFsm into AwaitingApproval"
    );
    let announces = station.announces.lock().await.clone();
    assert_eq!(announces.len(), 1);
    assert!(
        announces[0].2,
        "background approval announcement on Station 2 must pass start_conversation=true"
    );

    // Hands-free voice confirmation resolves the background worker approval and returns FSM to Idle!
    fsm.handle_transcribed_text("подтверждаю").await;
    let decision = tokio::time::timeout(Duration::from_secs(2), appr_task)
        .await
        .unwrap()
        .unwrap();
    assert!(decision.approved);
    assert_eq!(decision.reason, "approved");
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(station.run_ends.load(Ordering::SeqCst) >= 1);

    task_mgr.stop_all().await;
    opencode.stop().await;
}

#[tokio::test]
async fn test_phase3_silent_media_completion_skips_narration_and_marks_non_consolidate_eligible() {
    use engram_core::db::{ConversationDb, NewThread};
    use engram_core::opencode::voice_front::{
        MockFrontResponse, MockVoiceFrontBackend, VoiceFrontBackend, VoiceFrontClient,
    };

    let tmp = tempfile::TempDir::new().unwrap();
    let db = Arc::new(ConversationDb::open(tmp.path().join("engram.db")).unwrap());
    let active_thr = db
        .create_thread(NewThread::new(chrono::Utc::now().timestamp_millis()))
        .await
        .unwrap();

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    assert!(opencode.start().await.unwrap());

    let task_mgr = BackgroundTaskManager::new(Arc::clone(&opencode), store.clone(), None).await;
    task_mgr.set_db(Arc::clone(&db));

    let mock_vf = MockVoiceFrontBackend::new(vec![MockFrontResponse::text_chunks([
        "[[D:END]] Не должно вызываться.",
    ])]);
    let vf_client = Arc::new(VoiceFrontClient::new(
        Arc::clone(&mock_vf) as Arc<dyn VoiceFrontBackend>,
        Arc::new(OpenCodeConfig::default),
    ));

    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.configure_db(Arc::clone(&db)).await;
    fsm.set_task_manager(Arc::clone(&task_mgr));
    fsm.set_voice_front(Arc::clone(&vf_client));

    let notif = Arc::new(GentleNotificationQueue::new(
        Arc::new(|| FsmState::Idle),
        Arc::new(|| Instant::now() - Duration::from_secs(10)),
        Arc::new(|_| Box::pin(async { true })),
        0.0,
        12.0,
        8,
    ));
    let notif_cb = Arc::clone(&notif);
    task_mgr
        .set_completion_notify(Arc::new(move |payload| {
            notif_cb.enqueue_completion(payload);
        }))
        .await;
    let fsm_silent = Arc::clone(&fsm);
    task_mgr
        .set_silent_completion(Arc::new(move |payload| {
            let f = Arc::clone(&fsm_silent);
            tokio::spawn(async move {
                f.record_silent_worker_completion(payload).await;
            });
        }))
        .await;

    let _ = task_mgr
        .spawn(
            "Включить YouTube Music",
            "Открой YouTube Music и вызови media_play_browser_audio(action=\"start\")",
            None,
        )
        .await;
    let prompt_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if transport
            .sent
            .lock()
            .await
            .iter()
            .any(|m| m.get("method").and_then(|v| v.as_str()) == Some("session/prompt"))
        {
            break;
        }
        assert!(tokio::time::Instant::now() < prompt_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Station 2 media is already audible before worker finishes
    store.update_media(|m| {
        m.browser_streaming = true;
        m.playback_state = "playing".to_string();
    });
    transport
        .emit_delta("thr_1", "trn_1", "Включил часовой minimal techno сет на YouTube Music.")
        .await;
    transport.emit_completed("thr_1", "trn_1", None).await;

    let db_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let msgs = db
            .list_thread_messages(&active_thr.id, None, 20)
            .await
            .unwrap()
            .messages;
        if msgs.iter().any(|m| m.message.role == "assistant") {
            let asst = msgs.iter().find(|m| m.message.role == "assistant").unwrap();
            assert!(asst.message.content.contains("minimal techno"));
            assert!(
                !asst.message.consolidate_eligible,
                "silent media completion must set consolidate_eligible=false"
            );
            assert!(
                !msgs.iter().any(|m| m.message.kind.as_deref() == Some("task_event")),
                "no detached task_event spam"
            );
            break;
        }
        assert!(tokio::time::Instant::now() < db_deadline);
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    assert_eq!(notif.pending_count(), 0);
    assert_eq!(mock_vf.request_count().await, 0);
    assert!(
        station.announces.lock().await.is_empty(),
        "audible Station 2 media must NOT be interrupted by spoken completion narration"
    );

    task_mgr.stop_all().await;
    opencode.stop().await;
}

#[tokio::test]
async fn test_phase4_local_voice_defaults_and_hold_cue_pcm_precache() {
    use engram_core::config::{TtsChunkerSettings, TtsNormalizationMode, VoiceConfig};

    let vc = VoiceConfig::default();
    assert!((vc.vad_threshold - 0.45).abs() < f64::EPSILON);
    assert_eq!(vc.vad_silence_end_ms, 900);
    assert_eq!(vc.tts_voice, "F4");
    assert_eq!(vc.tts_speaker, "baya");
    assert_eq!(vc.tts_steps, 7);
    assert_eq!(vc.tts_normalization, TtsNormalizationMode::Tts);

    let chunker = TtsChunkerSettings::default();
    assert_eq!(chunker.min_first_chars, 18);
    assert_eq!(chunker.min_first_words, 3);
    assert_eq!(chunker.short_message_max_chars, 75);

    let store = StateStore::new(false);
    let opencode = OpenCodeClient::new(OpenCodeConfig::default(), Some(store.clone()), None);
    let ml = FakeMl::new(vec![], "");
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store,
        Arc::clone(&ml) as Arc<dyn MlBackend>,
        opencode,
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    assert!(fsm.prewarm_hold_cue().await);
    assert_eq!(ml.spoken.lock().await.as_slice(), &["Секунду…"]);

    // Second prewarm with unchanged voice signature hits RAM cache -> zero extra TTS calls
    assert!(fsm.prewarm_hold_cue().await);
    assert_eq!(ml.spoken.lock().await.len(), 1);
}

#[tokio::test]
async fn test_notification_queue_preserves_mixed_approvals_completions_and_requeues_on_barge_in() {
    use engram_core::dialogue::fsm::ResponseAudioTarget;
    use engram_core::dialogue::notifications::PendingNotification;
    use engram_core::opencode::task_manager::TaskCompletionPayload;
    use engram_core::opencode::voice_front::{
        MockFrontResponse, MockVoiceFrontBackend, VoiceFrontBackend, VoiceFrontClient,
    };

    // Part A: Queue pops ONE delivery unit per tick and re-enqueues on deliver() == false
    let delivered_batches: Arc<Mutex<Vec<(Vec<String>, ResponseAudioTarget)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let fail_once = Arc::new(AtomicBool::new(true));
    let batches_ref = Arc::clone(&delivered_batches);
    let fail_ref = Arc::clone(&fail_once);

    let notif = GentleNotificationQueue::new_with_target(
        Arc::new(|| FsmState::Idle),
        Arc::new(|| Instant::now() - Duration::from_secs(10)),
        Arc::new(|_, _| Box::pin(async { true })),
        0.0,
        0.0,
        8,
    )
    .with_batch_deliver(Arc::new(move |items: Vec<PendingNotification>, target| {
        let batches = Arc::clone(&batches_ref);
        let fail = Arc::clone(&fail_ref);
        Box::pin(async move {
            if fail.swap(false, Ordering::SeqCst) {
                return false;
            }
            let ids = items.into_iter().map(|i| i.task_id).collect();
            batches.lock().await.push((ids, target));
            true
        })
    }));

    notif.enqueue_completion(TaskCompletionPayload {
        task_id: "appr_1".to_string(),
        title: "Команда 1".to_string(),
        status: "waiting_approval".to_string(),
        summary: "Нужно подтверждение 1".to_string(),
        audio_target: ResponseAudioTarget::Station,
        is_media_playback: false,
        ask_user: false,
        approval_id: Some("a1".to_string()),
        approval_action: Some("rm -rf /tmp/1".to_string()),
        steps: Vec::new(),
        reasoning_summary: None,
        duration_ms: None,
    });
    notif.enqueue_completion(TaskCompletionPayload {
        task_id: "appr_2".to_string(),
        title: "Команда 2".to_string(),
        status: "waiting_approval".to_string(),
        summary: "Нужно подтверждение 2".to_string(),
        audio_target: ResponseAudioTarget::Station,
        is_media_playback: false,
        ask_user: false,
        approval_id: Some("a2".to_string()),
        approval_action: Some("rm -rf /tmp/2".to_string()),
        steps: Vec::new(),
        reasoning_summary: None,
        duration_ms: None,
    });
    notif.enqueue_completion(TaskCompletionPayload {
        task_id: "done_station".to_string(),
        title: "Итог Station".to_string(),
        status: "completed".to_string(),
        summary: "Готово на станции".to_string(),
        audio_target: ResponseAudioTarget::Station,
        is_media_playback: false,
        ask_user: false,
        approval_id: None,
        approval_action: None,
        steps: Vec::new(),
        reasoning_summary: None,
        duration_ms: None,
    });
    notif.enqueue_completion(TaskCompletionPayload {
        task_id: "done_web".to_string(),
        title: "Итог Web".to_string(),
        status: "completed".to_string(),
        summary: "Готово в вебе".to_string(),
        audio_target: ResponseAudioTarget::WebLive(42),
        is_media_playback: false,
        ask_user: false,
        approval_id: None,
        approval_action: None,
        steps: Vec::new(),
        reasoning_summary: None,
        duration_ms: None,
    });

    // Tick 1 fails -> re-enqueues appr_1 with zero loss (all 4 remain queued)
    assert!(!notif.flush_if_ready().await);
    assert_eq!(notif.pending_count(), 4);

    // Ticks 2..=5 deliver each unit cleanly without dropping approvals[1..], completions, or target 2+
    for _ in 0..4 {
        assert!(notif.flush_if_ready().await);
    }
    assert_eq!(notif.pending_count(), 0);
    let seen = delivered_batches.lock().await.clone();
    assert_eq!(seen.len(), 4);
    assert_eq!(seen[0].0.len(), 1);
    assert_eq!(seen[1].0.len(), 1);
    let appr_ids: Vec<&str> = vec![seen[0].0[0].as_str(), seen[1].0[0].as_str()];
    assert!(appr_ids.contains(&"appr_1") && appr_ids.contains(&"appr_2"));
    let remaining_targets: Vec<(&str, ResponseAudioTarget)> = seen[2..]
        .iter()
        .map(|(ids, t)| (ids[0].as_str(), *t))
        .collect();
    assert!(remaining_targets.contains(&("done_station", ResponseAudioTarget::Station)));
    assert!(remaining_targets.contains(&("done_web", ResponseAudioTarget::WebLive(42))));

    // Part B: End-to-end barge-in during narrate_background_items re-enqueues instead of losing result
    let store = StateStore::new(false);
    let opencode = OpenCodeClient::new(OpenCodeConfig::default(), Some(store.clone()), None);
    let mut slow_narr = MockFrontResponse::text_chunks(["[[D:END]] Готово."]);
    slow_narr.chunk_delay = Duration::from_millis(250);
    let mock_vf = MockVoiceFrontBackend::new(vec![
        slow_narr,
        MockFrontResponse::text_chunks(["[[D:END]] Результат доставлен со второй попытки."]),
    ]);
    let vf_client = Arc::new(VoiceFrontClient::new(
        Arc::clone(&mock_vf) as Arc<dyn VoiceFrontBackend>,
        Arc::new(OpenCodeConfig::default),
    ));
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        opencode,
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.set_voice_front(vf_client);

    let f_st = Arc::clone(&fsm);
    let f_id = Arc::clone(&fsm);
    let f_bt = Arc::clone(&fsm);
    let q = Arc::new(
        GentleNotificationQueue::new_with_target(
            Arc::new(move || f_st.state()),
            Arc::new(move || f_id.idle_since()),
            Arc::new(|_, _| Box::pin(async { true })),
            0.0,
            0.0,
            8,
        )
        .with_batch_deliver(Arc::new(move |items, target| {
            let f = Arc::clone(&f_bt);
            Box::pin(async move { f.deliver_background_notification_batch(items, target).await })
        })),
    );
    q.enqueue("w_barge", "Анализ", "completed", "Важный результат.");

    let q_flush = Arc::clone(&q);
    let flush_task = tokio::spawn(async move { q_flush.flush_if_ready().await });
    let wait_thinking = tokio::time::Instant::now() + Duration::from_secs(2);
    while fsm.state() != FsmState::Thinking {
        assert!(tokio::time::Instant::now() < wait_thinking);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Barge-in aborts narration -> res_rx returns Err -> flush returns false & re-enqueues item!
    fsm.handle_stop(true).await;
    assert!(!flush_task.await.unwrap());
    assert_eq!(q.pending_count(), 1, "barge-in interrupted result must be re-enqueued");

    // Next flush succeeds and speaks the result
    assert!(q.flush_if_ready().await);
    assert_eq!(q.pending_count(), 0);
    let done_dl = tokio::time::Instant::now() + Duration::from_secs(2);
    while station.announces.lock().await.is_empty() {
        assert!(tokio::time::Instant::now() < done_dl);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn test_hands_free_approval_reopens_mic_closes_on_race_and_ask_user_fallback_enters_followup() {
    use engram_core::dialogue::fsm::ResponseAudioTarget;
    use engram_core::opencode::task_manager::TaskCompletionPayload;
    use engram_core::opencode::voice_front::{
        MockFrontResponse, MockVoiceFrontBackend, VoiceFrontBackend, VoiceFrontClient,
    };

    // Part A: Unrecognized speech & empty STT in AwaitingApproval reopen Station 2 mic hands-free
    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    assert!(opencode.start().await.unwrap());
    let task_mgr = BackgroundTaskManager::new(Arc::clone(&opencode), store.clone(), None).await;
    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.set_task_manager(Arc::clone(&task_mgr));
    let tm_req = Arc::clone(&task_mgr);
    let tm_res = Arc::clone(&task_mgr);
    fsm.set_background_approval_hooks(
        Some(Arc::new(move |sid, action, aid| {
            let tm = Arc::clone(&tm_req);
            Box::pin(async move { tm.mark_waiting_approval(&sid, &action, Some(&aid)).await })
        })),
        Some(Arc::new(move |sid, approved| {
            let tm = Arc::clone(&tm_res);
            Box::pin(async move {
                tm.mark_approval_resolved(&sid, approved).await;
            })
        })),
    )
    .await;

    let f_st = Arc::clone(&fsm);
    let f_id = Arc::clone(&fsm);
    let f_bt = Arc::clone(&fsm);
    let notif = Arc::new(
        GentleNotificationQueue::new_with_target(
            Arc::new(move || f_st.state()),
            Arc::new(move || f_id.idle_since()),
            Arc::new(|_, _| Box::pin(async { true })),
            0.0,
            0.0,
            8,
        )
        .with_batch_deliver(Arc::new(move |items, target| {
            let f = Arc::clone(&f_bt);
            Box::pin(async move { f.deliver_background_notification_batch(items, target).await })
        })),
    );
    let n_cb = Arc::clone(&notif);
    task_mgr
        .set_completion_notify(Arc::new(move |p| n_cb.enqueue_completion(p)))
        .await;

    let _ = task_mgr.spawn("Очистка", "Удали кэш", None).await;
    let pdl = tokio::time::Instant::now() + Duration::from_secs(2);
    while !transport
        .sent
        .lock()
        .await
        .iter()
        .any(|m| m.get("method").and_then(|v| v.as_str()) == Some("session/prompt"))
    {
        assert!(tokio::time::Instant::now() < pdl);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let fsm_a = Arc::clone(&fsm);
    let appr_task = tokio::spawn(async move {
        fsm_a
            .handle_approval_request(engram_core::opencode::client::OpenCodeApprovalRequest {
                request_id: "p1".to_string(),
                session_id: "thr_1".to_string(),
                turn_id: Some("trn_1".to_string()),
                command: "rm -rf /tmp/test".to_string(),
                reason: "clean".to_string(),
                raw_params: json!({}),
            })
            .await
    });
    let qdl = tokio::time::Instant::now() + Duration::from_secs(2);
    while notif.pending_count() == 0 || store.get_pending_approval().is_none() {
        assert!(tokio::time::Instant::now() < qdl);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(notif.flush_if_ready().await);
    assert_eq!(fsm.state(), FsmState::AwaitingApproval);
    assert_eq!(station.announces.lock().await.len(), 1);

    // Unrelated utterance and empty STT must reopen Station 2 mic (silent WAV with start_conversation=true)
    fsm.handle_transcribed_text("а что это было").await;
    assert_eq!(fsm.state(), FsmState::AwaitingApproval);
    assert_eq!(station.announces.lock().await.len(), 2);
    assert!(station.announces.lock().await[1].2);

    fsm.handle_transcribed_text("").await;
    assert_eq!(fsm.state(), FsmState::AwaitingApproval);
    assert_eq!(station.announces.lock().await.len(), 3);
    assert!(station.announces.lock().await[2].2);

    fsm.handle_transcribed_text("подтверждаю").await;
    let dec = tokio::time::timeout(Duration::from_secs(2), appr_task)
        .await
        .unwrap()
        .unwrap();
    assert!(dec.approved);
    assert_eq!(fsm.state(), FsmState::Idle);

    // Part B: Web resolve during slow approval announce must close Station 2 mic after announce completes
    let slow_station = SpyStation::new(Duration::from_millis(100));
    let store_b = StateStore::new(false);
    let opencode_b = OpenCodeClient::new(OpenCodeConfig::default(), Some(store_b.clone()), None);
    let fsm_b = DialogueFsm::new(
        DialogueConfig::default(),
        store_b.clone(),
        FakeMl::new(vec![], ""),
        opencode_b,
        Arc::clone(&slow_station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;
    let (rec, _rx) = store_b.create_approval("rm -rf /tmp/race", "bg", 30.0, Some("appr-race".into()));
    let f_race = Arc::clone(&fsm_b);
    let aid_race = rec.approval_id.clone();
    let ann_task = tokio::spawn(async move {
        f_race
            .deliver_background_notification_batch(
                vec![engram_core::dialogue::notifications::PendingNotification {
                    task_id: "w_race".to_string(),
                    title: "Race task".to_string(),
                    status: "waiting_approval".to_string(),
                    summary: "wait".to_string(),
                    priority: 0,
                    enqueued_at: Instant::now(),
                    audio_target: ResponseAudioTarget::Station,
                    ask_user: false,
                    is_media_playback: false,
                    approval_id: Some(aid_race),
                    approval_action: Some("rm -rf /tmp/race".to_string()),
                    steps: Vec::new(),
                    reasoning_summary: None,
                    duration_ms: None,
                    source: "worker".to_string(),
                }],
                ResponseAudioTarget::Station,
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(25)).await;
    store_b.resolve_approval(&rec.approval_id, true, "web", false);
    assert!(ann_task.await.unwrap());
    assert_eq!(
        fsm_b.state(),
        FsmState::Idle,
        "resolved approval during announce must return FSM to Idle"
    );
    assert!(
        slow_station.run_ends.load(Ordering::SeqCst) >= 1,
        "Station 2 mic must receive send_run_end() when approval resolves mid-announce"
    );

    // Part C: [ASK_USER] narration-error fallback must transition cleanly into FollowUp without killing its own mic
    let mock_err_vf = MockVoiceFrontBackend::new(vec![MockFrontResponse {
        chunks: Vec::new(),
        tool_calls: Vec::new(),
        chunk_delay: Duration::ZERO,
        error: Some("503 upstream failure".to_string()),
    }]);
    let vf_err = Arc::new(VoiceFrontClient::new(
        Arc::clone(&mock_err_vf) as Arc<dyn VoiceFrontBackend>,
        Arc::new(OpenCodeConfig::default),
    ));
    let ask_station = SpyStation::new(Duration::ZERO);
    let ask_store = StateStore::new(false);
    let ask_oc = OpenCodeClient::new(OpenCodeConfig::default(), Some(ask_store.clone()), None);
    let ask_fsm = DialogueFsm::new(
        DialogueConfig::default(),
        ask_store,
        FakeMl::new(vec![], ""),
        ask_oc,
        Arc::clone(&ask_station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;
    ask_fsm.set_voice_front(vf_err);
    let f_s = Arc::clone(&ask_fsm);
    let f_i = Arc::clone(&ask_fsm);
    let f_b = Arc::clone(&ask_fsm);
    let ask_q = GentleNotificationQueue::new_with_target(
        Arc::new(move || f_s.state()),
        Arc::new(move || f_i.idle_since()),
        Arc::new(|_, _| Box::pin(async { true })),
        0.0,
        0.0,
        8,
    )
    .with_batch_deliver(Arc::new(move |items, target| {
        let f = Arc::clone(&f_b);
        Box::pin(async move { f.deliver_background_notification_batch(items, target).await })
    }));
    ask_q.enqueue_completion(TaskCompletionPayload {
        task_id: "w_ask_fb".to_string(),
        title: "SoundCloud".to_string(),
        status: "completed".to_string(),
        summary: "Включить без входа?".to_string(),
        audio_target: ResponseAudioTarget::Station,
        is_media_playback: false,
        ask_user: true,
        approval_id: None,
        approval_action: None,
        steps: Vec::new(),
        reasoning_summary: None,
        duration_ms: None,
    });
    let run_ends_before = ask_station.run_ends.load(Ordering::SeqCst);
    assert!(ask_q.flush_if_ready().await);
    assert_eq!(
        ask_fsm.state(),
        FsmState::FollowUp,
        "[ASK_USER] narration-error fallback must transition into FollowUp"
    );
    let ask_anns = ask_station.announces.lock().await.clone();
    assert_eq!(ask_anns.len(), 1);
    assert!(ask_anns[0].2, "fallback announce must open Station 2 mic");
    assert_eq!(
        ask_station.run_ends.load(Ordering::SeqCst),
        run_ends_before + 1,
        "only pre-fallback cleanup return_to_idle should run_end; post-speak must NOT kill FollowUp mic"
    );

    task_mgr.stop_all().await;
    opencode.stop().await;
}

#[tokio::test]
async fn test_handle_stop_abort_during_thinking_aborts_voice_front_before_delegation() {
    use engram_core::opencode::voice_front::{
        FrontToolCall, FrontToolFunction, MockFrontResponse, MockVoiceFrontBackend,
        VoiceFrontBackend, VoiceFrontClient,
    };

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    assert!(opencode.start().await.unwrap());
    let task_mgr = BackgroundTaskManager::new(Arc::clone(&opencode), store.clone(), None).await;

    let mut delayed_delegate = MockFrontResponse::text_and_tools(
        vec!["[[D:END]] Запускаю задачу."],
        vec![FrontToolCall {
            id: "vf_abort_1".to_string(),
            kind: "function".to_string(),
            function: FrontToolFunction {
                name: "delegate_to_brain".to_string(),
                arguments: r#"{"goal":"Не должна запуститься","mode":"new"}"#.to_string(),
            },
        }],
    );
    delayed_delegate.chunk_delay = Duration::from_millis(120);
    let mock_vf = MockVoiceFrontBackend::new(vec![delayed_delegate]);
    let vf_client = Arc::new(VoiceFrontClient::new(
        Arc::clone(&mock_vf) as Arc<dyn VoiceFrontBackend>,
        Arc::new(OpenCodeConfig::default),
    ));
    vf_client.set_task_manager(Arc::clone(&task_mgr));

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store,
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.set_task_manager(Arc::clone(&task_mgr));
    fsm.set_voice_front(vf_client);

    fsm.handle_wake_or_start(true).await;
    fsm.handle_transcribed_text("Запусти долгую задачу").await;
    assert_eq!(fsm.state(), FsmState::Thinking);

    fsm.handle_stop(true).await;
    assert_eq!(fsm.state(), FsmState::Idle);

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        task_mgr.list_tasks(true).is_empty(),
        "handle_stop(true) during Thinking must abort voice_front_task before delegate_to_brain executes"
    );

    task_mgr.stop_all().await;
    opencode.stop().await;
}

#[tokio::test]
async fn test_voice_front_multi_round_resets_directive_and_inserts_whitespace_separator() {
    use engram_core::opencode::voice_front::{
        FrontToolCall, FrontToolFunction, MockFrontResponse, MockVoiceFrontBackend,
        VoiceFrontBackend, VoiceFrontClient,
    };

    let store = StateStore::new(false);
    let opencode = OpenCodeClient::new(OpenCodeConfig::default(), Some(store.clone()), None);
    // Round 0 emits [[D:END]] + text + memory_recall (which needs Round 1).
    // Round 1 emits no tag and asks a direct question -> must NOT re-latch Round 0's [[D:END]]!
    let mock_vf = MockVoiceFrontBackend::new(vec![
        MockFrontResponse::text_and_tools(
            vec!["[[D:END]] Сейчас проверю."],
            vec![FrontToolCall {
                id: "call_mr_1".to_string(),
                kind: "function".to_string(),
                function: FrontToolFunction {
                    name: "memory_recall".to_string(),
                    arguments: r#"{"query":"музыка"}"#.to_string(),
                },
            }],
        ),
        MockFrontResponse::text_chunks(["Нашёл пару вариантов. Включить первый?"]),
    ]);
    let vf_client = Arc::new(VoiceFrontClient::new(
        Arc::clone(&mock_vf) as Arc<dyn VoiceFrontBackend>,
        Arc::new(OpenCodeConfig::default),
    ));

    let station = SpyStation::new(Duration::ZERO);
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        opencode,
        Arc::clone(&station) as Arc<dyn StationBridge>,
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.set_voice_front(vf_client);

    fsm.handle_wake_or_start(true).await;
    fsm.handle_transcribed_text("Что я обычно слушаю?").await;

    let dl = tokio::time::Instant::now() + Duration::from_secs(2);
    while fsm.state() != FsmState::FollowUp {
        assert!(
            tokio::time::Instant::now() < dl,
            "Round 1 question must enter FollowUp instead of re-latching Round 0 [[D:END]] (state={:?})",
            fsm.state()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let snap = store.snapshot(None, None, false);
    let asst_text = snap["dialogue"]["transcript"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["role"] == "assistant")
        .unwrap()["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        asst_text.contains("Сейчас проверю. Нашёл пару вариантов."),
        "multi-round text must insert whitespace separator, got: {asst_text:?}"
    );
}

#[tokio::test]
async fn test_live_credentials_update_dynamically_toggles_task_event_suppression() {
    use engram_core::opencode::voice_front::VoiceFrontClient;

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    // Cold boot without workspace_id or base_url -> VoiceFrontClient starts disabled
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    assert!(opencode.start().await.unwrap());
    let task_mgr = BackgroundTaskManager::new(Arc::clone(&opencode), store.clone(), None).await;
    let vf_client = VoiceFrontClient::http_for_opencode(
        Arc::clone(&opencode),
        Some(Arc::clone(&task_mgr)),
        None,
        None,
    );
    assert!(!vf_client.is_enabled());

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.set_task_manager(Arc::clone(&task_mgr));
    fsm.set_voice_front(Arc::clone(&vf_client));

    // Before live credentials: VoiceFront disabled -> task_event row IS emitted
    let _ = task_mgr.spawn("До ключей", "Проверка 1", None).await;
    let before_events = store.snapshot(None, None, false)["dialogue"]["transcript"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "task_event")
        .count();
    assert!(before_events >= 1);

    // Live credential setup via Web UI flips VoiceFrontClient::is_enabled() -> true dynamically
    opencode.update_credentials(Some("sk-live-test".to_string()), Some("ws-live-1".to_string()));
    assert!(vf_client.is_enabled());

    let _ = task_mgr.spawn("После ключей", "Проверка 2", None).await;
    let after_events = store.snapshot(None, None, false)["dialogue"]["transcript"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "task_event")
        .count();
    assert_eq!(
        after_events, before_events,
        "enabling VoiceFront live via update_credentials must suppress new detached task_event rows"
    );

    task_mgr.stop_all().await;
    opencode.stop().await;
}

#[tokio::test]
async fn test_gentle_notification_queue_delivers_in_quiet_web_live_listening_and_waits_during_speech()
{
    use engram_core::dialogue::fsm::{ResponseAudioTarget, WebVoiceOutEvent};
    use engram_core::opencode::task_manager::TaskCompletionPayload;
    use engram_core::opencode::voice_front::{
        MockFrontResponse, MockVoiceFrontBackend, VoiceFrontBackend, VoiceFrontClient,
    };

    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    assert!(opencode.start().await.unwrap());

    // Frame 1: user actively speaking (VadState::Speaking, not finalized yet)
    // Frame 2: quiet room frame (VadState::WaitingSpeech, prob 0.05)
    let ml = FakeMl::new(
        vec![
            VadDecision {
                state: VadState::Speaking,
                speech_prob: 0.92,
                should_finalize: false,
                reason: "speaking".to_string(),
            },
            VadDecision {
                state: VadState::WaitingSpeech,
                speech_prob: 0.05,
                should_finalize: false,
                reason: "quiet".to_string(),
            },
        ],
        "",
    );
    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        ml,
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;

    let mock_vf = MockVoiceFrontBackend::new(vec![
        MockFrontResponse::text_chunks([
            "[[D:END]] На Нью-Йорк Таймс сегодня главная тема — саммит по искусственному интеллекту.",
        ]),
        MockFrontResponse::text_chunks([
            "[[D:END]] Вторая задача тоже завершена в режиме ожидания.",
        ]),
    ]);
    let vf_client = Arc::new(VoiceFrontClient::new(
        Arc::clone(&mock_vf) as Arc<dyn VoiceFrontBackend>,
        Arc::new(OpenCodeConfig::default),
    ));
    fsm.set_voice_front(Arc::clone(&vf_client));

    let f_state = Arc::clone(&fsm);
    let f_idle = Arc::clone(&fsm);
    let f_ready = Arc::clone(&fsm);
    let f_batch = Arc::clone(&fsm);
    let notif = Arc::new(
        GentleNotificationQueue::new_with_target(
            Arc::new(move || f_state.state()),
            Arc::new(move || f_idle.idle_since()),
            Arc::new(|_, _| Box::pin(async { true })),
            0.05, // 50 ms quiet grace window
            12.0,
            8,
        )
        .with_delivery_ready(Arc::new(move || {
            f_ready.can_deliver_background_notification()
        }))
        .with_batch_deliver(Arc::new(move |items, target| {
            let f = Arc::clone(&f_batch);
            Box::pin(async move { f.deliver_background_notification_batch(items, target).await })
        })),
    );

    // 1. Start Web Live Voice -> FSM sits in Listening (quiet)
    let (sid, mut web_rx) = fsm.start_web_live_session().await;
    assert_eq!(fsm.state(), FsmState::Listening);
    assert!(
        fsm.can_deliver_background_notification(),
        "quiet Web Live Listening must allow background delivery"
    );

    notif.enqueue_completion(TaskCompletionPayload {
        task_id: "worker_nyt_live".to_string(),
        title: "Новости NYT".to_string(),
        status: "completed".to_string(),
        summary: "Главная тема дня — саммит по искусственному интеллекту.".to_string(),
        audio_target: ResponseAudioTarget::WebLive(sid),
        is_media_playback: false,
        ask_user: false,
        approval_id: None,
        approval_action: None,
        steps: Vec::new(),
        reasoning_summary: None,
        duration_ms: Some(1200.0),
    });

    // 2. Active user speech during Web Live Listening MUST defer notification delivery
    tokio::time::sleep(Duration::from_millis(70)).await;
    fsm.handle_web_audio_frame(sid, &[0u8; 640]).await;
    assert_eq!(fsm.state(), FsmState::Listening);
    assert!(
        !fsm.can_deliver_background_notification(),
        "active VAD speech in Web Live Listening must block background delivery"
    );
    assert!(
        !notif.flush_if_ready().await,
        "notification must stay queued while user is speaking in Web Live"
    );
    assert_eq!(notif.pending_count(), 1);

    // 3. Once back in quiet Web Live Listening past the grace window -> delivers proactively!
    fsm.interrupt_web_live_session(sid).await;
    fsm.handle_web_audio_frame(sid, &[0u8; 640]).await;
    assert_eq!(fsm.state(), FsmState::Listening);
    assert!(fsm.can_deliver_background_notification());

    // Immediately before 50 ms quiet grace window -> still waits
    assert!(
        notif
            .pop_ready_batch(Some(fsm.idle_since() + Duration::from_millis(10)))
            .is_empty(),
        "must respect quiet grace window in Web Live Listening"
    );

    tokio::time::sleep(Duration::from_millis(70)).await;
    assert!(
        notif.flush_if_ready().await,
        "notification must deliver during quiet Web Live Listening"
    );
    assert_eq!(notif.pending_count(), 0);

    // Confirm audio streamed to Web Live channel (never Station 2) and auto-resumes Listening
    let mut saw_audio_end = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(150), web_rx.recv()).await {
            Ok(Some(WebVoiceOutEvent::AudioEnd)) => {
                saw_audio_end = true;
                break;
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    assert!(saw_audio_end, "narrated notification must stream audio to Web Live");
    assert!(
        station.announces.lock().await.is_empty(),
        "Web Live notification must never leak to Station 2"
    );

    fsm.notify_web_playback_done(sid).await;
    let mut resumed = false;
    for _ in 0..40 {
        if fsm.state() == FsmState::Listening && fsm.can_deliver_background_notification() {
            resumed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        resumed,
        "Web Live must cleanly auto-resume quiet Listening after narrated notification"
    );

    // 4. Existing Idle behavior remains intact once Web Live stops
    fsm.stop_web_live_session(sid).await;
    assert_eq!(fsm.state(), FsmState::Idle);
    assert!(fsm.can_deliver_background_notification());
    notif.enqueue_completion(TaskCompletionPayload {
        task_id: "worker_idle_check".to_string(),
        title: "Проверка Idle".to_string(),
        status: "completed".to_string(),
        summary: "Готово в режиме ожидания.".to_string(),
        audio_target: ResponseAudioTarget::None,
        is_media_playback: false,
        ask_user: false,
        approval_id: None,
        approval_action: None,
        steps: Vec::new(),
        reasoning_summary: None,
        duration_ms: Some(500.0),
    });
    tokio::time::sleep(Duration::from_millis(70)).await;
    assert!(notif.flush_if_ready().await);
    assert_eq!(fsm.state(), FsmState::Idle);

    opencode.stop().await;
}

#[tokio::test]
async fn test_early_thinking_deferred_stt_end_and_hands_free_speech_merge_avoids_orphan_db_rows() {
    use engram_core::db::ConversationDb;
    use engram_core::opencode::voice_front::{
        MockFrontResponse, MockVoiceFrontBackend, VoiceFrontBackend, VoiceFrontClient,
    };

    let tmp = tempfile::tempdir().unwrap();
    let db = Arc::new(ConversationDb::open(tmp.path().join("engram.db")).unwrap());
    let store = StateStore::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: true,
            ..Default::default()
        },
        Some(store.clone()),
        None,
    );
    assert!(opencode.start().await.unwrap());

    // Round 1 is intentionally delayed before its first token so the user can resume speech
    // inside the 1.5s early-Thinking grace window.
    let mut delayed_first = MockFrontResponse::text_chunks(["[[D:END]] Не должно прозвучать."]);
    delayed_first.chunk_delay = Duration::from_secs(2);
    let mock_vf = MockVoiceFrontBackend::new(vec![
        delayed_first,
        MockFrontResponse::text_chunks(["[[D:END]] Хорошо, включаю джаз на кухне."]),
    ]);
    let vf_client = Arc::new(VoiceFrontClient::new(
        Arc::clone(&mock_vf) as Arc<dyn VoiceFrontBackend>,
        Arc::new(OpenCodeConfig::default),
    ));

    let ml = FakeMl::new(
        vec![
            // First utterance finalizes immediately after buffered PCM >= 3200B.
            VadDecision {
                state: VadState::SpeechEnded,
                speech_prob: 0.05,
                should_finalize: true,
                reason: "silence_end".into(),
            },
            // 3 consecutive speaking frames during early Thinking trigger hands-free continuation.
            VadDecision {
                state: VadState::Speaking,
                speech_prob: 0.85,
                should_finalize: false,
                reason: String::new(),
            },
            VadDecision {
                state: VadState::Speaking,
                speech_prob: 0.88,
                should_finalize: false,
                reason: String::new(),
            },
            VadDecision {
                state: VadState::Speaking,
                speech_prob: 0.90,
                should_finalize: false,
                reason: String::new(),
            },
            // Second half finalizes immediately.
            VadDecision {
                state: VadState::SpeechEnded,
                speech_prob: 0.05,
                should_finalize: true,
                reason: "silence_end".into(),
            },
        ],
        "Включи пожалуйста",
    );

    let station = SpyStation::new(Duration::ZERO);
    let publisher = SpyPublisher::new();
    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn MlBackend>,
        Arc::clone(&opencode),
        Arc::clone(&station) as Arc<dyn StationBridge>,
        Arc::clone(&publisher) as Arc<dyn AudioClipPublisher>,
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.configure_db(Arc::clone(&db)).await;
    fsm.set_voice_front(Arc::clone(&vf_client));

    // 1. First half of utterance enters Thinking with deferred SttEnd.
    fsm.handle_wake_or_start(true).await;
    fsm.handle_audio_frame(&vec![10u8; 4096]).await;
    assert_eq!(fsm.state(), FsmState::Thinking);
    assert_eq!(
        station.stt_ends.load(Ordering::SeqCst),
        0,
        "send_stt_end must be deferred during early-Thinking grace window"
    );

    // Wait for STT #1 and VoiceFront #1 to start (before first token arrives).
    let vf1_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if ml.stt_calls.load(Ordering::SeqCst) >= 1 && mock_vf.request_count().await >= 1 {
            break;
        }
        assert!(tokio::time::Instant::now() < vf1_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        station.stt_ends.load(Ordering::SeqCst),
        0,
        "Station mic must remain open while waiting for first token inside grace window"
    );

    // Deferred user message must not yet be written to SQLite while inside grace window.
    let active_thr = db.get_active_thread().await.unwrap().expect("active thread");
    let db_before_merge = db
        .list_thread_messages(&active_thr.id, None, 20)
        .await
        .unwrap()
        .messages;
    assert!(
        db_before_merge.is_empty(),
        "first half must stay deferred in memory until grace window closes"
    );

    // 2. User resumes speaking hands-free during early Thinking -> cancels turn 1 & re-enters Listening.
    *ml.stt_text.lock().await = "джаз на кухне".to_string();
    for _ in 0..3 {
        fsm.handle_audio_frame(&vec![20u8; 1024]).await;
    }
    assert_eq!(
        fsm.state(),
        FsmState::Listening,
        "resumed speech during early Thinking must re-enter Listening hands-free"
    );
    assert_eq!(
        station.stt_ends.load(Ordering::SeqCst),
        0,
        "hands-free continuation must not send SttEnd"
    );

    // 3. Second half finalizes -> merged text is sent to VoiceFront and persisted once.
    fsm.handle_audio_frame(&vec![30u8; 4096]).await;

    let done_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let msgs = db
            .list_thread_messages(&active_thr.id, None, 20)
            .await
            .unwrap()
            .messages;
        if fsm.state() == FsmState::Idle && msgs.iter().any(|m| m.message.role == "assistant") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < done_deadline,
            "merged turn must complete and return to Idle (state={:?})",
            fsm.state()
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    assert!(
        station.stt_ends.load(Ordering::SeqCst) >= 1,
        "deferred SttEnd must flush once first token / completion occurs"
    );

    // VoiceFront request #2 must receive the merged utterance.
    let reqs = mock_vf.requests.lock().await;
    assert_eq!(reqs.len(), 2);
    assert!(
        reqs[1].messages.iter().any(|m| {
            m.role == "user" && m.content.as_deref() == Some("Включи пожалуйста джаз на кухне")
        }),
        "VoiceFront must receive merged prefix + continuation"
    );
    drop(reqs);

    // StateStore transcript must have exactly ONE user entry (updated in place, no duplicate).
    let snap = store.snapshot(None, None, false);
    let live_user_entries: Vec<&Value> = snap["dialogue"]["transcript"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["role"] == "user")
        .collect();
    assert_eq!(live_user_entries.len(), 1);
    assert_eq!(
        live_user_entries[0]["text"],
        "Включи пожалуйста джаз на кухне"
    );

    // SQLite must contain exactly ONE user row with the merged text (no orphan fragment row).
    let db_msgs = db
        .list_thread_messages(&active_thr.id, None, 20)
        .await
        .unwrap()
        .messages;
    let db_user_msgs: Vec<_> = db_msgs
        .iter()
        .filter(|m| m.message.role == "user")
        .collect();
    assert_eq!(db_user_msgs.len(), 1);
    assert_eq!(db_user_msgs[0].message.content, "Включи пожалуйста джаз на кухне");

    opencode.stop().await;
}

#[tokio::test]
async fn test_web_ptt_held_suppresses_silero_silence_end_and_finalizes_on_release() {
    let store = StateStore::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig {
            mock_mode: true,
            ..Default::default()
        },
        Some(store.clone()),
        None,
    );
    assert!(opencode.start().await.unwrap());

    struct CountingSttMl {
        decisions: Mutex<Vec<VadDecision>>,
        stt_bytes: Mutex<Vec<usize>>,
    }
    #[async_trait]
    impl MlBackend for CountingSttMl {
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
        async fn vad_reset(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn vad_frame(&self, _session_id: &str, _pcm16: &[u8]) -> anyhow::Result<VadDecision> {
            let mut q = self.decisions.lock().await;
            if !q.is_empty() {
                Ok(q.remove(0))
            } else {
                Ok(VadDecision {
                    state: VadState::SpeechEnded,
                    speech_prob: 0.0,
                    should_finalize: true,
                    reason: "already_finalized".into(),
                })
            }
        }
        async fn stt_transcribe(&self, pcm16: &[u8], _sample_rate: u32) -> anyhow::Result<SttResult> {
            self.stt_bytes.lock().await.push(pcm16.len());
            Ok(SttResult {
                text: "Привет".into(),
                engine: "fake_stt".into(),
                latency_ms: 15.0,
                language: "ru".into(),
            })
        }
        async fn tts_synthesize(&self, _text: &str) -> anyhow::Result<TtsAudio> {
            Ok(TtsAudio {
                pcm16: [1, 0, 2, 0].repeat(64),
                sample_rate: 24000,
                engine: "fake_tts".into(),
                latency_ms: 10.0,
            })
        }
        fn tts_sample_rate(&self) -> u32 {
            24000
        }
    }

    let ml = Arc::new(CountingSttMl {
        decisions: Mutex::new(vec![
            VadDecision {
                state: VadState::Speaking,
                speech_prob: 0.85,
                should_finalize: false,
                reason: String::new(),
            },
            VadDecision {
                state: VadState::SpeechEnded,
                speech_prob: 0.02,
                should_finalize: true,
                reason: "silence_end".into(),
            },
        ]),
        stt_bytes: Mutex::new(Vec::new()),
    });

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::clone(&ml) as Arc<dyn MlBackend>,
        Arc::clone(&opencode),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;

    let (sid, _web_rx) = fsm.start_web_live_session().await;
    assert_eq!(fsm.state(), FsmState::Listening);

    // Hold PTT -> Silero silence_end must be suppressed without finalizing.
    fsm.set_web_ptt_held(sid, true).await;
    fsm.handle_web_audio_frame(sid, &vec![5u8; 2000]).await;
    fsm.handle_web_audio_frame(sid, &vec![6u8; 2000]).await; // triggers silence_end while held
    assert_eq!(
        fsm.state(),
        FsmState::Listening,
        "web_ptt_held=true must suppress Silero silence_end auto-finalization"
    );
    assert!(
        ml.stt_bytes.lock().await.is_empty(),
        "STT must not run while PTT is still held"
    );

    // Additional speech while still holding PTT is still buffered.
    fsm.handle_web_audio_frame(sid, &vec![7u8; 1600]).await;
    assert_eq!(fsm.state(), FsmState::Listening);

    // Release PTT -> finalizes immediately with the full buffered utterance (5600 bytes).
    fsm.set_web_ptt_held(sid, false).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if !ml.stt_bytes.lock().await.is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "releasing PTT after deferred silence_end must finalize immediately"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(*ml.stt_bytes.lock().await, vec![5600]);

    fsm.stop_web_live_session(sid).await;
    opencode.stop().await;
}

#[tokio::test]
async fn test_worker_codemode_execute_step_preserves_args_and_result_into_db_and_transcript() {
    use engram_core::db::ConversationDb;
    use engram_core::dialogue::fsm::ResponseAudioTarget;
    use engram_core::opencode::voice_front::{
        MockFrontResponse, MockVoiceFrontBackend, VoiceFrontBackend, VoiceFrontClient,
    };
    use engram_core::state::{ThinkingStepKind, ThinkingStepStatus};

    let tmp = tempfile::tempdir().unwrap();
    let db = Arc::new(ConversationDb::open(tmp.path().join("engram.db")).unwrap());
    let store = StateStore::new(false);
    let transport = TestOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&transport) as Arc<dyn OpenCodeBackend>),
    );
    assert!(opencode.start().await.unwrap());

    let task_mgr = BackgroundTaskManager::new(Arc::clone(&opencode), store.clone(), None).await;

    let mock_vf = MockVoiceFrontBackend::new(vec![MockFrontResponse::text_chunks([
        "[[D:END]] Главная новость NYT уже открыта.",
    ])]);
    let vf_client = Arc::new(VoiceFrontClient::new(
        Arc::clone(&mock_vf) as Arc<dyn VoiceFrontBackend>,
        Arc::new(OpenCodeConfig::default),
    ));
    vf_client.set_task_manager(Arc::clone(&task_mgr));

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        FakeMl::new(vec![], ""),
        Arc::clone(&opencode),
        SpyStation::new(Duration::ZERO),
        SpyPublisher::new(),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.configure_db(Arc::clone(&db)).await;
    fsm.set_task_manager(Arc::clone(&task_mgr));
    fsm.set_voice_front(Arc::clone(&vf_client));

    // Spawn worker and wait for its session to be registered.
    let spawned = task_mgr
        .spawn_with_target(
            "Открыть NYT",
            "Открой главную страницу NYT в браузере",
            None,
            ResponseAudioTarget::None,
        )
        .await;
    let task_id = spawned["task_id"].as_str().unwrap().to_string();

    let sid_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let worker_sid = loop {
        if let Some(sid) = task_mgr.primary_worker_session_id().await {
            break sid;
        }
        assert!(tokio::time::Instant::now() < sid_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    };

    // Simulate OpenCode codemode `execute`: pending ({}) -> running (code) -> completed ({}, output).
    transport
        .emit_sse(
            "message.part.updated",
            json!({
                "type": "message.part.updated",
                "properties": {
                    "part": {
                        "id": "part_exec_1",
                        "sessionID": worker_sid,
                        "callID": "call_exec_1",
                        "type": "tool",
                        "tool": "execute",
                        "state": { "status": "pending", "input": {} }
                    }
                }
            }),
        )
        .await;
    transport
        .emit_sse(
            "message.part.updated",
            json!({
                "type": "message.part.updated",
                "properties": {
                    "part": {
                        "id": "part_exec_1",
                        "sessionID": worker_sid,
                        "callID": "call_exec_1",
                        "type": "tool",
                        "tool": "execute",
                        "state": {
                            "status": "running",
                            "input": { "code": "await tools.shell({ command: \"agent-browser open https://nytimes.com\" })" }
                        }
                    }
                }
            }),
        )
        .await;
    // Verify live worker current_step unwraps from placeholder "MCP: execute" while running.
    let running_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(task) = store
            .list_tasks(true)
            .into_iter()
            .find(|t| t.task_id == task_id)
        {
            if task.current_step.as_deref() == Some("agent-browser: open nytimes.com") {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < running_deadline,
            "live worker current_step must upgrade from placeholder execute on pending->running unwrap"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    transport
        .emit_sse(
            "message.part.updated",
            json!({
                "type": "message.part.updated",
                "properties": {
                    "part": {
                        "id": "part_exec_1",
                        "sessionID": worker_sid,
                        "callID": "call_exec_1",
                        "type": "tool",
                        "tool": "execute",
                        "state": {
                            "status": "completed",
                            "input": {},
                            "output": "Opened NYTimes homepage"
                        }
                    }
                }
            }),
        )
        .await;

    // Wait for step completion to propagate into StateStore background task snapshot.
    let step_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let step = loop {
        if let Some(task) = store
            .list_tasks(true)
            .into_iter()
            .find(|t| t.task_id == task_id)
        {
            if let Some(s) = task
                .steps
                .into_iter()
                .find(|s| s.id == "call_exec_1" && s.status == ThinkingStepStatus::Completed)
            {
                break s;
            }
        }
        assert!(tokio::time::Instant::now() < step_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    };

    assert_eq!(step.kind, ThinkingStepKind::Command);
    assert_eq!(step.label, "agent-browser: open nytimes.com");
    assert!(
        step.args_json
            .as_deref()
            .is_some_and(|a| a.contains("agent-browser open https://nytimes.com")),
        "args_json must be preserved across pending->running->completed: {:?}",
        step.args_json
    );
    assert_eq!(
        step.result_preview.as_deref(),
        Some("Opened NYTimes homepage")
    );
    assert_ne!(
        step.detail.as_deref(),
        Some("completed"),
        "bare 'completed' status must not clobber meaningful detail"
    );

    // Deliver completion via narration and verify persisted SQLite tool_call keeps args & preview.
    let completed_payload = engram_core::dialogue::notifications::PendingNotification {
        task_id: task_id.clone(),
        title: "Открыть NYT".to_string(),
        status: "completed".to_string(),
        summary: "Открыл главную страницу NYT.".to_string(),
        priority: 0,
        enqueued_at: Instant::now(),
        audio_target: ResponseAudioTarget::None,
        ask_user: false,
        is_media_playback: false,
        approval_id: None,
        approval_action: None,
        steps: vec![step],
        reasoning_summary: None,
        duration_ms: Some(420.0),
        source: "worker".to_string(),
    };
    assert!(
        fsm.deliver_background_notification_batch(
            vec![completed_payload],
            ResponseAudioTarget::None,
        )
        .await
    );

    let active_thr = db.get_active_thread().await.unwrap().expect("active thread");
    let msgs = db
        .list_thread_messages(&active_thr.id, None, 20)
        .await
        .unwrap()
        .messages;
    let narrated = msgs
        .iter()
        .find(|m| m.message.role == "assistant")
        .expect("narrated assistant message persisted");
    assert_eq!(narrated.tool_calls.len(), 1);
    let tc = &narrated.tool_calls[0];
    assert_eq!(tc.name, "agent-browser: open nytimes.com");
    assert_eq!(tc.kind.as_deref(), Some("command"));
    assert!(
        tc.args_json
            .as_deref()
            .is_some_and(|a| a.contains("agent-browser open https://nytimes.com")),
        "SQLite tool_call must preserve args_json: {:?}",
        tc.args_json
    );
    assert_eq!(tc.result_preview.as_deref(), Some("Opened NYTimes homepage"));

    task_mgr.stop_all().await;
    opencode.stop().await;
}

#[tokio::test]
async fn test_acceptance_calendar_v2_migration_all_day_switching_ics_boundaries_and_http_guards() {
    use engram_core::calendar_ics::{fold_ics_line, render_ics_calendar};
    use engram_core::db::{CalendarDbError, ConversationDb, NewCalendarEvent, UpdateCalendarEvent};

    // 1. Existing v2 SQLite DB migrates cleanly to v3, preserving existing data
    let tmp = tempfile::TempDir::new().unwrap();
    let db_path = tmp.path().join("legacy_v2.db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE background_tasks (
                task_id TEXT PRIMARY KEY,
                title TEXT,
                status TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT 'background',
                summary TEXT,
                progress TEXT,
                error TEXT,
                steps_json TEXT,
                output_tail TEXT,
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );
            INSERT INTO background_tasks (task_id, title, status, kind, created_at_ms, updated_at_ms)
            VALUES ('v2-task', 'Pre-existing v2 task', 'completed', 'background', 1000, 2000);
            PRAGMA user_version = 2;",
        )
        .unwrap();
    }

    let db = Arc::new(ConversationDb::open(&db_path).unwrap());
    let tasks = db.list_background_tasks(10).await.unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].task_id, "v2-task");

    // 2. all_day switching true <-> false on PATCH and boundary values
    let ev = db
        .create_calendar_event(NewCalendarEvent {
            title: "Переключение".into(),
            description: "Комментарий".into(),
            start_at: "2028-02-29T10:00:00+03:00".into(),
            end_at: Some("2028-02-29T10:00:00+03:00".into()), // end_at == start_at allowed
            all_day: false,
            rrule: None,
            location: None,
            color: None,
            created_by: "user".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(ev.start_at, "2028-02-29T07:00:00Z");
    assert_eq!(ev.end_at.as_deref(), Some("2028-02-29T07:00:00Z"));
    // Zero-duration timed event must omit DTEND per RFC 5545 §3.6.1
    let zero_ics = render_ics_calendar(std::slice::from_ref(&ev), "ENGRAM");
    assert!(zero_ics.contains("DTSTART:20280229T070000Z\r\n"));
    assert!(!zero_ics.contains("DTEND:"));

    // Switching all_day=true without converting existing RFC3339 start_at/end_at must fail cleanly
    let bad_switch = db
        .update_calendar_event(
            &ev.id,
            UpdateCalendarEvent {
                all_day: Some(true),
                start_at: Some("2028-02-29".into()),
                ..Default::default() // existing RFC3339 end_at remains incompatible
            },
        )
        .await;
    assert!(matches!(bad_switch, Err(CalendarDbError::InvalidInput(_))));

    // Switching all_day=true while clearing end_at succeeds
    let switched_all_day = db
        .update_calendar_event(
            &ev.id,
            UpdateCalendarEvent {
                all_day: Some(true),
                start_at: Some("2028-02-29".into()),
                end_at: Some(None),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(switched_all_day.all_day);
    assert_eq!(switched_all_day.start_at, "2028-02-29");
    assert_eq!(switched_all_day.end_at, None);

    // Leap-day & year-boundary exclusive DTEND in RFC 5545 ICS + 4-byte emoji UTF-8 folding
    let nye = db
        .create_calendar_event(NewCalendarEvent {
            title: "Новый год 🎉".into(),
            description: "Праздник ".to_string() + &"🎉".repeat(30),
            start_at: "2026-12-31".into(),
            end_at: None,
            all_day: true,
            rrule: None,
            location: None,
            color: Some("#2563eb".into()),
            created_by: "ai".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let ics = render_ics_calendar(&[switched_all_day, nye], "ENGRAM");
    for line in ics.split("\r\n") {
        assert!(line.len() <= 75, "ICS line exceeded 75 octets: {line:?}");
    }
    let unfolded = ics.replace("\r\n ", "");
    assert!(unfolded.contains("DTSTART;VALUE=DATE:20280229\r\n"));
    assert!(unfolded.contains("DTEND;VALUE=DATE:20280301\r\n"));
    assert!(unfolded.contains("DTSTART;VALUE=DATE:20261231\r\n"));
    assert!(unfolded.contains("DTEND;VALUE=DATE:20270101\r\n"));
    let folded_emoji = fold_ics_line(&format!("SUMMARY:{}", "🎉".repeat(30)));
    assert_eq!(folded_emoji.replace("\r\n ", ""), format!("SUMMARY:{}", "🎉".repeat(30)));

    // 3. HTTP guards: 503 when DB is absent; empty token 401 + Cache-Control headers when attached
    let mut cfg = AppConfig::default();
    cfg.server.host = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.admin_host = "127.0.0.1".into();
    cfg.server.admin_port = 0;
    cfg.server.admin_token = engram_core::config::SecretString::secret("cal-sec");
    let srv = EngramHttpServer::new(cfg, StateStore::new(false));
    srv.start().await.unwrap();
    let base = format!("http://127.0.0.1:{}", srv.admin_bound_port());
    let http = reqwest::Client::new();

    let unavailable = http
        .get(format!("{base}/api/calendar/events"))
        .bearer_auth("cal-sec")
        .send()
        .await
        .unwrap();
    assert_eq!(unavailable.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);

    srv.set_conversation_db(Arc::clone(&db)).await;

    let sub_resp = http
        .get(format!("{base}/api/calendar/subscription"))
        .bearer_auth("cal-sec")
        .send()
        .await
        .unwrap();
    assert_eq!(sub_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        sub_resp.headers().get(reqwest::header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    let sub_json: Value = sub_resp.json().await.unwrap();
    let feed_path = sub_json["feed_path"].as_str().unwrap().to_string();

    for empty_uri in ["/api/calendar/feed.ics?token=", "/api/calendar/feed.ics?token=%20%20"] {
        let resp = http.get(format!("{base}{empty_uri}")).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers().get(reqwest::header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
    }

    let feed_ok = http.get(format!("{base}{feed_path}")).send().await.unwrap();
    assert_eq!(feed_ok.status(), reqwest::StatusCode::OK);
    assert_eq!(
        feed_ok.headers().get(reqwest::header::CACHE_CONTROL).unwrap(),
        "no-cache, no-store, must-revalidate"
    );

    // Explicit "description": null on POST /api/calendar/events is accepted and defaults to ""
    let null_desc_resp = http
        .post(format!("{base}/api/calendar/events"))
        .bearer_auth("cal-sec")
        .json(&serde_json::json!({
            "title": "Null desc test",
            "description": null,
            "start_at": "2026-05-20T10:00:00Z"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(null_desc_resp.status(), reqwest::StatusCode::CREATED);
    let null_desc_json: Value = null_desc_resp.json().await.unwrap();
    assert_eq!(null_desc_json["event"]["description"], "");

    srv.stop().await;
}

#[tokio::test]
async fn test_calendar_ai_task_http_crud_manual_run_scheduler_and_ics() {
    use chrono::{Duration as ChronoDuration, Utc};
    use engram_core::calendar_ics::format_utc_rfc3339;
    use engram_core::calendar_scheduler::run_scheduler_tick;
    use engram_core::db::ConversationDb;

    let tmp = tempfile::TempDir::new().unwrap();
    let db = Arc::new(ConversationDb::open(tmp.path().join("engram.db")).unwrap());
    let state = StateStore::new(false);

    let mut cfg = AppConfig::default();
    cfg.server.host = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.admin_host = "127.0.0.1".into();
    cfg.server.admin_port = 0;
    cfg.server.admin_token = engram_core::config::SecretString::secret("ai-cal-sec");
    cfg.opencode.mock_mode = true;

    let srv = EngramHttpServer::new(cfg.clone(), state.clone());
    srv.set_conversation_db(Arc::clone(&db)).await;
    srv.start().await.unwrap();
    let base = format!("http://127.0.0.1:{}", srv.admin_bound_port());
    let http = reqwest::Client::new();

    // 1. POST ai_task without task_prompt -> 400
    let bad_ai = http
        .post(format!("{base}/api/calendar/events"))
        .bearer_auth("ai-cal-sec")
        .json(&serde_json::json!({
            "kind": "ai_task",
            "title": "Пустой промпт",
            "start_at": "2030-05-10T09:00:00Z"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_ai.status(), reqwest::StatusCode::BAD_REQUEST);

    // 2. POST normal event + valid recurring ai_task
    let future_start = format_utc_rfc3339(&(Utc::now() + ChronoDuration::hours(3)));
    let normal_resp: Value = http
        .post(format!("{base}/api/calendar/events"))
        .bearer_auth("ai-cal-sec")
        .json(&serde_json::json!({
            "title": "Обычное событие",
            "start_at": future_start
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let normal_id = normal_resp["event"]["id"].as_str().unwrap().to_string();
    assert_eq!(normal_resp["event"]["kind"], "event");
    assert_eq!(normal_resp["event"]["enabled"], true);

    let ai_resp = http
        .post(format!("{base}/api/calendar/events"))
        .bearer_auth("ai-cal-sec")
        .json(&serde_json::json!({
            "kind": "ai_task",
            "title": "Утренняя сводка",
            "task_prompt": "Проверь новости и сделай краткий обзор",
            "start_at": future_start,
            "rrule": "FREQ=DAILY",
            "enabled": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ai_resp.status(), reqwest::StatusCode::CREATED);
    let ai_json: Value = ai_resp.json().await.unwrap();
    let ai_id = ai_json["event"]["id"].as_str().unwrap().to_string();
    assert_eq!(ai_json["event"]["kind"], "ai_task");
    assert_eq!(ai_json["event"]["next_run_at"], future_start);

    // 3. POST /run returns 503 before task_manager is wired
    let run_unavail = http
        .post(format!("{base}/api/calendar/events/{ai_id}/run"))
        .bearer_auth("ai-cal-sec")
        .send()
        .await
        .unwrap();
    assert_eq!(run_unavail.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);

    // Wire mock OpenCodeClient + BackgroundTaskManager
    let opencode = OpenCodeClient::new(cfg.opencode.clone(), Some(state.clone()), None);
    opencode.start().await.unwrap();
    let task_mgr = BackgroundTaskManager::new(Arc::clone(&opencode), state.clone(), None).await;
    task_mgr.set_db(Arc::clone(&db));
    srv.set_task_manager(Arc::clone(&task_mgr)).await;

    // 4. POST /run rejects normal event with 400 and missing id with 404
    let run_normal = http
        .post(format!("{base}/api/calendar/events/{normal_id}/run"))
        .bearer_auth("ai-cal-sec")
        .send()
        .await
        .unwrap();
    assert_eq!(run_normal.status(), reqwest::StatusCode::BAD_REQUEST);

    let run_missing = http
        .post(format!("{base}/api/calendar/events/no-such-id/run"))
        .bearer_auth("ai-cal-sec")
        .send()
        .await
        .unwrap();
    assert_eq!(run_missing.status(), reqwest::StatusCode::NOT_FOUND);

    // 5. Manual run on ai_task triggers BackgroundTaskManager & preserves scheduled next_run_at
    let run_ok = http
        .post(format!("{base}/api/calendar/events/{ai_id}/run"))
        .bearer_auth("ai-cal-sec")
        .send()
        .await
        .unwrap();
    assert_eq!(run_ok.status(), reqwest::StatusCode::OK);
    let run_json: Value = run_ok.json().await.unwrap();
    assert_eq!(run_json["ok"], true);
    assert_eq!(run_json["status"], "triggered");
    let spawned_tid = run_json["task_id"].as_str().unwrap().to_string();
    assert!(!spawned_tid.is_empty());
    assert_eq!(run_json["event"]["last_task_id"], spawned_tid);
    assert_eq!(run_json["event"]["last_run_status"], "triggered");
    assert_eq!(run_json["event"]["next_run_at"], future_start);
    assert!(state.get_task(&spawned_tid).is_some());

    // 6. PATCH toggling enabled=false omits paused ai_task from .ics feed while enabled ai_task appears
    let sub: Value = http
        .get(format!("{base}/api/calendar/subscription"))
        .bearer_auth("ai-cal-sec")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let feed_path = sub["feed_path"].as_str().unwrap().to_string();

    let ics_active = http
        .get(format!("{base}{feed_path}"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
        .replace("\r\n ", "");
    assert!(ics_active.contains("CATEGORIES:ENGRAM-AI-TASK"));
    assert!(ics_active.contains("SUMMARY:[AI] Утренняя сводка"));

    let pause_resp: Value = http
        .patch(format!("{base}/api/calendar/events/{ai_id}"))
        .bearer_auth("ai-cal-sec")
        .json(&serde_json::json!({ "enabled": false }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pause_resp["event"]["enabled"], false);
    assert!(pause_resp["event"]["next_run_at"].is_null());

    let ics_paused = http
        .get(format!("{base}{feed_path}"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
        .replace("\r\n ", "");
    assert!(!ics_paused.contains("Утренняя сводка"));

    // 7. PATCH switching normal event -> ai_task without prompt fails 400, with prompt succeeds
    let bad_promote = http
        .patch(format!("{base}/api/calendar/events/{normal_id}"))
        .bearer_auth("ai-cal-sec")
        .json(&serde_json::json!({ "kind": "ai_task" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_promote.status(), reqwest::StatusCode::BAD_REQUEST);

    let ok_promote: Value = http
        .patch(format!("{base}/api/calendar/events/{normal_id}"))
        .bearer_auth("ai-cal-sec")
        .json(&serde_json::json!({
            "kind": "ai_task",
            "task_prompt": "Выполни проверку статуса"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ok_promote["event"]["kind"], "ai_task");
    assert!(ok_promote["event"]["next_run_at"].as_str().is_some());

    // 8. Scheduler tick catches up an already-armed ai_task within 900s after downtime once and does NOT double-fire
    // Wait briefly so the mock manual worker finishes and frees a worker slot.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let due_dt = Utc::now() + ChronoDuration::seconds(30);
    let due_start = format_utc_rfc3339(&due_dt);
    let due_ev: Value = http
        .post(format!("{base}/api/calendar/events"))
        .bearer_auth("ai-cal-sec")
        .json(&serde_json::json!({
            "kind": "ai_task",
            "title": "Плановый запуск",
            "task_prompt": "Сделай быструю проверку",
            "start_at": due_start,
            "rrule": "FREQ=DAILY",
            "enabled": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let due_id = due_ev["event"]["id"].as_str().unwrap().to_string();
    assert_eq!(due_ev["event"]["next_run_at"], due_start);

    // Tick 120s after the armed slot (well within 900s catch-up window) -> fires once
    let tick_after_downtime = due_dt + ChronoDuration::seconds(120);
    let fired_1 = run_scheduler_tick(&db, &task_mgr, tick_after_downtime).await;
    assert_eq!(fired_1, 1);
    let fired_2 = run_scheduler_tick(&db, &task_mgr, tick_after_downtime).await;
    assert_eq!(fired_2, 0, "scheduler must not double-fire the same slot");

    let after = db.get_calendar_event(&due_id).await.unwrap().unwrap();
    assert_eq!(after.last_run_slot.as_deref(), Some(due_start.as_str()));
    assert_eq!(after.last_run_status.as_deref(), Some("triggered"));
    assert!(after.last_task_id.is_some());
    assert_ne!(after.next_run_at.as_deref(), Some(due_start.as_str()));

    task_mgr.stop_all().await;
    opencode.stop().await;
    srv.stop().await;
}

#[test]
fn test_acceptance_calendar_scheduler_rrule_edge_cases_and_dst() {
    use chrono::{DateTime, FixedOffset, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Utc};
    use engram_core::calendar_scheduler::{compute_next_run_at_in_tz, parse_and_validate_rrule};

    let utc = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);

    // 1. Adversarial & malformed RRULE rejection
    for bad in [
        "FREQ=DAILY;INTERVAL=0",
        "FREQ=DAILY;INTERVAL=1000",
        "FREQ=DAILY;INTERVAL=99999999999999999999",
        "FREQ=DAILY;COUNT=0",
        "FREQ=DAILY;COUNT=10000",
        "FREQ=DAILY;COUNT=99999999999999999999",
        "FREQ=WEEKLY;BYDAY=0MO",
        "FREQ=WEEKLY;BYDAY=6MO",
        "FREQ=WEEKLY;BYDAY=-6FR",
        "FREQ=WEEKLY;BYDAY=MO,",
        "FREQ=WEEKLY;BYDAY=,MO",
        "FREQ=DAILY\0;INTERVAL=1",
        "FREQ=DAILY; INTERVAL=1",
        &format!("FREQ=DAILY;BYDAY={}", "MO,".repeat(100)),
    ] {
        assert!(
            parse_and_validate_rrule(Some(bad), false).is_err(),
            "expected parse_and_validate_rrule to reject {bad:?}"
        );
    }

    // Unsupported scheduler modifiers are flagged and return None from compute_next_run_at_in_tz
    for unsupported in [
        "FREQ=MONTHLY;BYDAY=2MO",
        "FREQ=WEEKLY;BYDAY=1MO",
        "FREQ=DAILY;BYDAY=MO",
        "FREQ=MONTHLY;BYMONTHDAY=15",
        "FREQ=WEEKLY;WKST=SU",
    ] {
        let parsed = parse_and_validate_rrule(Some(unsupported), false)
            .unwrap()
            .unwrap();
        assert!(
            parsed.has_unsupported_scheduler_modifiers,
            "expected unsupported modifier flag for {unsupported}"
        );
        assert_eq!(
            compute_next_run_at_in_tz(
                "2026-05-01T09:00:00Z",
                false,
                Some(unsupported),
                utc("2026-05-01T08:00:00Z"),
                None,
                &Utc,
            ),
            None
        );
    }

    // 2. MONTHLY with COUNT=3 on Jan 31 skips Feb/Apr without burning COUNT (Jan 31, Mar 31, May 31)
    assert_eq!(
        compute_next_run_at_in_tz(
            "2026-01-31T10:00:00Z",
            false,
            Some("FREQ=MONTHLY;COUNT=3"),
            utc("2026-04-01T00:00:00Z"),
            Some("2026-03-31T10:00:00Z"),
            &Utc,
        ),
        Some(utc("2026-05-31T10:00:00Z"))
    );
    assert_eq!(
        compute_next_run_at_in_tz(
            "2026-01-31T10:00:00Z",
            false,
            Some("FREQ=MONTHLY;COUNT=3"),
            utc("2026-05-31T10:00:01Z"),
            Some("2026-05-31T10:00:00Z"),
            &Utc,
        ),
        None
    );

    // 3. YEARLY on leap day with COUNT=2 and INTERVAL=2
    assert_eq!(
        compute_next_run_at_in_tz(
            "2024-02-29",
            true,
            Some("FREQ=YEARLY;COUNT=2"),
            utc("2025-01-01T00:00:00Z"),
            Some("2024-02-29T09:00:00Z"),
            &Utc,
        ),
        Some(utc("2028-02-29T09:00:00Z"))
    );
    assert_eq!(
        compute_next_run_at_in_tz(
            "2024-02-29",
            true,
            Some("FREQ=YEARLY;COUNT=2"),
            utc("2028-02-29T09:00:01Z"),
            Some("2028-02-29T09:00:00Z"),
            &Utc,
        ),
        None
    );
    assert_eq!(
        compute_next_run_at_in_tz(
            "2024-02-29",
            true,
            Some("FREQ=YEARLY;INTERVAL=2"),
            utc("2025-01-01T00:00:00Z"),
            None,
            &Utc,
        ),
        Some(utc("2028-02-29T09:00:00Z"))
    );

    // 4. WEEKLY;BYDAY starting on Saturday (not in BYDAY) with COUNT=3 and fast-forward
    // 2026-05-09 is Saturday -> occurrences: Mon May 11 (1), Wed May 13 (2), Mon May 18 (3)
    assert_eq!(
        compute_next_run_at_in_tz(
            "2026-05-09T09:00:00Z",
            false,
            Some("FREQ=WEEKLY;BYDAY=MO,WE;COUNT=3"),
            utc("2026-05-14T00:00:00Z"),
            Some("2026-05-13T09:00:00Z"),
            &Utc,
        ),
        Some(utc("2026-05-18T09:00:00Z"))
    );
    assert_eq!(
        compute_next_run_at_in_tz(
            "2026-05-09T09:00:00Z",
            false,
            Some("FREQ=WEEKLY;BYDAY=MO,WE;COUNT=3"),
            utc("2026-05-25T00:00:00Z"),
            None,
            &Utc,
        ),
        None
    );

    // 5. Synthetic EU-like DST timezone (2026-03-29 02:00..03:00 spring-forward gap; 2026-10-25 02:00..03:00 fall-back)
    #[derive(Clone, Copy)]
    struct SyntheticEuTz;

    impl SyntheticEuTz {
        fn cet() -> FixedOffset {
            FixedOffset::east_opt(3600).unwrap()
        }
        fn cest() -> FixedOffset {
            FixedOffset::east_opt(7200).unwrap()
        }
        fn is_summer_utc(utc_dt: NaiveDateTime) -> bool {
            let spring_utc = NaiveDate::from_ymd_opt(2026, 3, 29)
                .unwrap()
                .and_hms_opt(1, 0, 0)
                .unwrap();
            let fall_utc = NaiveDate::from_ymd_opt(2026, 10, 25)
                .unwrap()
                .and_hms_opt(1, 0, 0)
                .unwrap();
            utc_dt >= spring_utc && utc_dt < fall_utc
        }
    }

    impl TimeZone for SyntheticEuTz {
        type Offset = FixedOffset;
        fn from_offset(offset: &Self::Offset) -> Self {
            let _ = offset;
            SyntheticEuTz
        }
        fn offset_from_local_date(&self, local: &NaiveDate) -> LocalResult<Self::Offset> {
            let mid = local.and_hms_opt(12, 0, 0).unwrap();
            LocalResult::Single(if Self::is_summer_utc(mid) {
                Self::cest()
            } else {
                Self::cet()
            })
        }
        fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> LocalResult<Self::Offset> {
            let spring_start = NaiveDate::from_ymd_opt(2026, 3, 29)
                .unwrap()
                .and_hms_opt(2, 0, 0)
                .unwrap();
            let spring_end = NaiveDate::from_ymd_opt(2026, 3, 29)
                .unwrap()
                .and_hms_opt(3, 0, 0)
                .unwrap();
            if *local >= spring_start && *local < spring_end {
                return LocalResult::None;
            }
            let fall_start = NaiveDate::from_ymd_opt(2026, 10, 25)
                .unwrap()
                .and_hms_opt(2, 0, 0)
                .unwrap();
            let fall_end = NaiveDate::from_ymd_opt(2026, 10, 25)
                .unwrap()
                .and_hms_opt(3, 0, 0)
                .unwrap();
            if *local >= fall_start && *local < fall_end {
                return LocalResult::Ambiguous(Self::cest(), Self::cet());
            }
            if *local >= spring_end && *local < fall_start {
                LocalResult::Single(Self::cest())
            } else {
                LocalResult::Single(Self::cet())
            }
        }
        fn offset_from_utc_date(&self, utc: &NaiveDate) -> Self::Offset {
            self.offset_from_utc_datetime(&utc.and_hms_opt(12, 0, 0).unwrap())
        }
        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> Self::Offset {
            if Self::is_summer_utc(*utc) {
                Self::cest()
            } else {
                Self::cet()
            }
        }
    }

    // Spring-forward gap: 02:30 on 2026-03-29 shifts +1h to 03:30 CEST (01:30Z), then 2026-03-30 returns to 02:30 CEST (00:30Z)
    let spring_next = compute_next_run_at_in_tz(
        "2026-03-28T01:30:00Z", // 02:30 CET
        false,
        Some("FREQ=DAILY"),
        utc("2026-03-28T01:30:01Z"),
        Some("2026-03-28T01:30:00Z"),
        &SyntheticEuTz,
    );
    assert_eq!(spring_next, Some(utc("2026-03-29T01:30:00Z")));

    let after_spring = compute_next_run_at_in_tz(
        "2026-03-28T01:30:00Z",
        false,
        Some("FREQ=DAILY"),
        utc("2026-03-29T01:30:01Z"),
        Some("2026-03-29T01:30:00Z"),
        &SyntheticEuTz,
    );
    assert_eq!(after_spring, Some(utc("2026-03-30T00:30:00Z")));

    // Fall-back ambiguous hour: 02:30 on 2026-10-25 fires once at earliest (00:30Z), then advances to 2026-10-26 02:30 CET (01:30Z)
    let fall_first = compute_next_run_at_in_tz(
        "2026-10-24T00:30:00Z", // 02:30 CEST
        false,
        Some("FREQ=DAILY"),
        utc("2026-10-24T00:30:01Z"),
        Some("2026-10-24T00:30:00Z"),
        &SyntheticEuTz,
    );
    assert_eq!(fall_first, Some(utc("2026-10-25T00:30:00Z")));

    let fall_no_dup = compute_next_run_at_in_tz(
        "2026-10-24T00:30:00Z",
        false,
        Some("FREQ=DAILY"),
        utc("2026-10-25T00:30:01Z"),
        Some("2026-10-25T00:30:00Z"),
        &SyntheticEuTz,
    );
    assert_eq!(fall_no_dup, Some(utc("2026-10-26T01:30:00Z")));
}

#[tokio::test]
async fn test_acceptance_calendar_ai_task_auth_stale_busy_validation_index_and_ics_safety() {
    use chrono::{Duration as ChronoDuration, Utc};
    use engram_core::calendar_ics::{format_utc_rfc3339, render_ics_calendar};
    use engram_core::calendar_scheduler::{run_scheduler_tick, CATCHUP_WINDOW_SECS};
    use engram_core::config::render_opencode_config_json;
    use engram_core::db::{CalendarEventRow, ConversationDb, NewCalendarEvent, CALENDAR_KIND_AI_TASK};
    use engram_core::opencode::client::InMemoryMockOpenCodeBackend;
    use std::collections::HashMap;

    let tmp = tempfile::TempDir::new().unwrap();
    let db_path = tmp.path().join("engram.db");
    let db = Arc::new(ConversationDb::open(&db_path).unwrap());
    let state = StateStore::new(false);

    // 1. Verify partial index idx_calendar_events_due_ai_tasks is used by SQLite query planner
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let mut stmt = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT id FROM calendar_events
                 WHERE kind = 'ai_task' AND enabled = 1 AND next_run_at IS NOT NULL AND next_run_at <= ?1
                 ORDER BY next_run_at ASC",
            )
            .unwrap();
        let plan_lines: Vec<String> = stmt
            .query_map(["2026-05-10T10:00:00Z"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            plan_lines
                .iter()
                .any(|line| line.contains("idx_calendar_events_due_ai_tasks")),
            "expected due ai_tasks query to use partial index, got plan: {plan_lines:?}"
        );
    }

    // 2. Verify read-only OpenCode permission mode blocks calendar_create, calendar_update, and calendar_delete
    let ro_out = tmp.path().join("opencode-ro.json");
    let ro_env = HashMap::from([("OPENCODE_PERMISSION_MODE".to_string(), "read-only".to_string())]);
    let ro_cfg = AppConfig::load_from_map(&ro_env);
    render_opencode_config_json(&ro_cfg.opencode, &ro_out, &ro_env).unwrap();
    let ro_doc: Value = serde_json::from_str(&std::fs::read_to_string(&ro_out).unwrap()).unwrap();
    for agent_name in ["engram_voice", "engram_worker"] {
        let rules = ro_doc["agents"][agent_name]["permissions"]
            .as_array()
            .unwrap();
        assert_eq!(
            eval_opencode_permission_effect(rules, "engram-tasks_calendar_list"),
            "allow",
            "{agent_name} read-only must allow calendar_list"
        );
        for blocked in [
            "engram-tasks_calendar_create",
            "engram-tasks_calendar_update",
            "engram-tasks_calendar_delete",
        ] {
            assert_eq!(
                eval_opencode_permission_effect(rules, blocked),
                "deny",
                "{agent_name} read-only must deny {blocked}"
            );
        }
    }

    // 3. Start HTTP server with auth and non-auto-reply mock backend so worker capacity can be tested deterministically
    let mut cfg = AppConfig::default();
    cfg.server.host = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.admin_host = "127.0.0.1".into();
    cfg.server.admin_port = 0;
    cfg.server.admin_token = engram_core::config::SecretString::secret("ai-sec-2");
    cfg.opencode.mock_mode = true;

    let mock_backend = InMemoryMockOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(cfg.opencode.clone(), Some(state.clone()), Some(mock_backend));
    opencode.start().await.unwrap();
    let task_mgr = BackgroundTaskManager::new(Arc::clone(&opencode), state.clone(), None).await;
    task_mgr.set_db(Arc::clone(&db));

    let srv = EngramHttpServer::new(cfg.clone(), state.clone());
    srv.set_conversation_db(Arc::clone(&db)).await;
    srv.set_task_manager(Arc::clone(&task_mgr)).await;
    srv.start().await.unwrap();
    let base = format!("http://127.0.0.1:{}", srv.admin_bound_port());
    let http = reqwest::Client::new();

    // 4. Unauthorized POST /run is rejected with 401
    let unauth_run = http
        .post(format!("{base}/api/calendar/events/any-id/run"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_run.status(), reqwest::StatusCode::UNAUTHORIZED);

    // 5. Security & input validation bounds on task_prompt and ai_task RRULE modifiers
    let future_start = format_utc_rfc3339(&(Utc::now() + ChronoDuration::hours(4)));
    for payload in [
        serde_json::json!({
            "kind": "ai_task",
            "title": "NUL prompt",
            "task_prompt": "hello\0world",
            "start_at": future_start,
        }),
        serde_json::json!({
            "kind": "ai_task",
            "title": "Oversized prompt",
            "task_prompt": "a".repeat(16_001),
            "start_at": future_start,
        }),
        serde_json::json!({
            "kind": "ai_task",
            "title": "Unsupported BYDAY ordinal",
            "task_prompt": "check",
            "start_at": future_start,
            "rrule": "FREQ=MONTHLY;BYDAY=2MO",
        }),
        serde_json::json!({
            "kind": "ai_task",
            "title": "Unsupported BYMONTHDAY",
            "task_prompt": "check",
            "start_at": future_start,
            "rrule": "FREQ=MONTHLY;BYMONTHDAY=15",
        }),
    ] {
        let resp = http
            .post(format!("{base}/api/calendar/events"))
            .bearer_auth("ai-sec-2")
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "expected 400 for payload {payload}"
        );
    }

    // 6. PATCH clearing task_prompt=null on ai_task fails 400, while downgrading ai_task -> event succeeds and clears next_run_at
    let created_ai: Value = http
        .post(format!("{base}/api/calendar/events"))
        .bearer_auth("ai-sec-2")
        .json(&serde_json::json!({
            "kind": "ai_task",
            "title": "Convertible task",
            "task_prompt": "Initial prompt",
            "start_at": future_start,
            "enabled": true,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let conv_id = created_ai["event"]["id"].as_str().unwrap().to_string();

    let clear_prompt_err = http
        .patch(format!("{base}/api/calendar/events/{conv_id}"))
        .bearer_auth("ai-sec-2")
        .json(&serde_json::json!({ "task_prompt": null }))
        .send()
        .await
        .unwrap();
    assert_eq!(clear_prompt_err.status(), reqwest::StatusCode::BAD_REQUEST);

    let downgrade_ok: Value = http
        .patch(format!("{base}/api/calendar/events/{conv_id}"))
        .bearer_auth("ai-sec-2")
        .json(&serde_json::json!({ "kind": "event", "task_prompt": null }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(downgrade_ok["event"]["kind"], "event");
    assert!(downgrade_ok["event"]["task_prompt"].is_null());
    assert!(downgrade_ok["event"]["next_run_at"].is_null());

    // 7. One-shot ai_task fires once, clears next_run_at, and editing title/prompt does NOT re-fire it
    let now = Utc::now();
    let oneshot_dt = now + ChronoDuration::seconds(20);
    let oneshot_slot = format_utc_rfc3339(&oneshot_dt);
    let oneshot = db
        .create_calendar_event(NewCalendarEvent {
            title: "One-shot check".into(),
            start_at: oneshot_slot.clone(),
            kind: CALENDAR_KIND_AI_TASK.into(),
            task_prompt: Some("Run once".into()),
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(oneshot.next_run_at.as_deref(), Some(oneshot_slot.as_str()));
    assert_eq!(
        run_scheduler_tick(&db, &task_mgr, oneshot_dt + ChronoDuration::seconds(30)).await,
        1
    );
    let oneshot_after = db.get_calendar_event(&oneshot.id).await.unwrap().unwrap();
    assert_eq!(oneshot_after.last_run_slot.as_deref(), Some(oneshot_slot.as_str()));
    assert_eq!(oneshot_after.next_run_at, None);

    let edited_oneshot: Value = http
        .patch(format!("{base}/api/calendar/events/{}", oneshot.id))
        .bearer_auth("ai-sec-2")
        .json(&serde_json::json!({
            "title": "One-shot renamed",
            "task_prompt": "Updated prompt"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        edited_oneshot["event"]["next_run_at"].is_null(),
        "editing non-schedule fields on completed one-shot must not re-arm next_run_at"
    );
    assert_eq!(
        run_scheduler_tick(&db, &task_mgr, oneshot_dt + ChronoDuration::seconds(60)).await,
        0
    );

    // 7b. Creating a daily task with start_at 5 min in the past schedules tomorrow (not immediate);
    //     pausing & resuming after a past slot also does NOT fire the skipped slot.
    let past_5m = now - ChronoDuration::minutes(5);
    let past_daily = db
        .create_calendar_event(NewCalendarEvent {
            title: "Daily created past slot".into(),
            start_at: format_utc_rfc3339(&past_5m),
            rrule: Some("FREQ=DAILY".into()),
            kind: CALENDAR_KIND_AI_TASK.into(),
            task_prompt: Some("Daily check".into()),
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let expected_tomorrow = format_utc_rfc3339(&(past_5m + ChronoDuration::days(1)));
    assert_eq!(
        past_daily.next_run_at.as_deref(),
        Some(expected_tomorrow.as_str()),
        "daily task created 5m after start_at must schedule tomorrow, not fire immediately"
    );
    let resumed_past_oneshot = db
        .create_calendar_event(NewCalendarEvent {
            title: "Paused past one-shot".into(),
            start_at: format_utc_rfc3339(&(now - ChronoDuration::minutes(5))),
            kind: CALENDAR_KIND_AI_TASK.into(),
            task_prompt: Some("Should not backfill".into()),
            enabled: false,
            ..Default::default()
        })
        .await
        .unwrap();
    let resumed_row = db
        .update_calendar_event(
            &resumed_past_oneshot.id,
            engram_core::db::UpdateCalendarEvent {
                enabled: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        resumed_row.next_run_at, None,
        "resuming a paused one-shot within 15m after start_at must not backfill-fire it"
    );

    // 8. Stale slots older than CATCHUP_WINDOW_SECS (900s) are skipped without firing and advanced cleanly
    let stale_recurring_start = format_utc_rfc3339(&(now + ChronoDuration::hours(1)));
    let stale_rec = db
        .create_calendar_event(NewCalendarEvent {
            title: "Stale recurring".into(),
            start_at: stale_recurring_start,
            rrule: Some("FREQ=DAILY".into()),
            kind: CALENDAR_KIND_AI_TASK.into(),
            task_prompt: Some("Daily check".into()),
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let stale_oneshot = db
        .create_calendar_event(NewCalendarEvent {
            title: "Stale one-shot".into(),
            start_at: format_utc_rfc3339(&(now + ChronoDuration::hours(1))),
            kind: CALENDAR_KIND_AI_TASK.into(),
            task_prompt: Some("One-shot stale".into()),
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let future_after_stale = now + ChronoDuration::hours(1) + ChronoDuration::seconds(CATCHUP_WINDOW_SECS + 120);
    assert_eq!(run_scheduler_tick(&db, &task_mgr, future_after_stale).await, 0);
    let stale_rec_after = db.get_calendar_event(&stale_rec.id).await.unwrap().unwrap();
    assert!(stale_rec_after.last_run_at.is_none(), "stale recurring slot must not fire");
    assert!(
        stale_rec_after.next_run_at.as_deref() > stale_rec.next_run_at.as_deref(),
        "stale recurring task must advance next_run_at"
    );
    let stale_oneshot_after = db.get_calendar_event(&stale_oneshot.id).await.unwrap().unwrap();
    assert!(stale_oneshot_after.last_run_at.is_none(), "stale one-shot slot must not fire");
    assert_eq!(stale_oneshot_after.next_run_at, None, "stale one-shot must clear next_run_at");

    // 9. Paused ai_task is skipped by scheduler tick, can still be manually triggered via POST /run,
    //    and once both worker slots are busy, a 3rd manual POST /run returns 429 skipped_busy
    let paused_ai = db
        .create_calendar_event(NewCalendarEvent {
            title: "Paused manual task".into(),
            start_at: format_utc_rfc3339(&(now - ChronoDuration::seconds(10))),
            kind: CALENDAR_KIND_AI_TASK.into(),
            task_prompt: Some("Manual test".into()),
            enabled: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(paused_ai.next_run_at, None);
    assert_eq!(run_scheduler_tick(&db, &task_mgr, now).await, 0);

    // Slot 1 is already occupied by `oneshot`; manual run on paused task takes slot 2 -> 200 OK
    let manual_paused = http
        .post(format!("{base}/api/calendar/events/{}/run", paused_ai.id))
        .bearer_auth("ai-sec-2")
        .send()
        .await
        .unwrap();
    assert_eq!(manual_paused.status(), reqwest::StatusCode::OK);
    let manual_paused_json: Value = manual_paused.json().await.unwrap();
    assert_eq!(manual_paused_json["status"], "triggered");
    assert!(manual_paused_json["event"]["next_run_at"].is_null());

    // Both worker slots are now occupied -> next manual POST /run returns 429 TOO_MANY_REQUESTS with skipped_busy
    let busy_resp = http
        .post(format!("{base}/api/calendar/events/{}/run", paused_ai.id))
        .bearer_auth("ai-sec-2")
        .send()
        .await
        .unwrap();
    assert_eq!(busy_resp.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    let busy_json: Value = busy_resp.json().await.unwrap();
    assert_eq!(busy_json["ok"], false);
    assert_eq!(busy_json["status"], "skipped_busy");
    assert_eq!(busy_json["error"], "worker_capacity_reached");
    assert_eq!(busy_json["event"]["last_run_status"], "skipped_busy");

    // 10. ICS rendering safety: CRLF injection in task_prompt, >1000 char truncation, no double [AI]/[ИИ] prefix, 75-octet fold
    let hostile_ai = CalendarEventRow {
        id: "ai-ics-hostile".to_string(),
        title: "[AI] Уже с префиксом".to_string(),
        description: String::new(),
        start_at: "2026-05-10T09:00:00Z".to_string(),
        end_at: None,
        all_day: false,
        rrule: Some("FREQ=DAILY".to_string()),
        location: None,
        color: None,
        created_by: "user".to_string(),
        created_at: "2026-05-01T00:00:00Z".to_string(),
        updated_at: "2026-05-01T00:00:00Z".to_string(),
        kind: CALENDAR_KIND_AI_TASK.to_string(),
        task_prompt: Some(format!(
            "Строка 1\r\nBEGIN:VEVENT\rSUMMARY:INJECTED\n{}",
            "Я".repeat(1200)
        )),
        enabled: true,
        last_run_at: None,
        last_run_slot: None,
        last_task_id: None,
        last_run_status: None,
        next_run_at: None,
    };
    let ru_prefix_ai = CalendarEventRow {
        id: "ai-ics-ru".to_string(),
        title: "[ИИ] Сводка".to_string(),
        task_prompt: Some("Короткий промпт".to_string()),
        ..hostile_ai.clone()
    };
    let ics = render_ics_calendar(&[hostile_ai, ru_prefix_ai], "ENGRAM");
    for line in ics.split("\r\n") {
        assert!(line.len() <= 75, "ICS line exceeded 75 octets: {line:?}");
    }
    let unfolded = ics.replace("\r\n ", "");
    assert_eq!(
        unfolded.matches("BEGIN:VEVENT\r\n").count(),
        2,
        "CRLF injection in task_prompt must not create extra VEVENTs"
    );
    assert!(unfolded.contains("SUMMARY:[AI] Уже с префиксом\r\n"));
    assert!(!unfolded.contains("SUMMARY:[AI] [AI]"));
    assert!(unfolded.contains("SUMMARY:[ИИ] Сводка\r\n"));
    assert!(unfolded.contains("…\r\n"));

    task_mgr.stop_all().await;
    opencode.stop().await;
    srv.stop().await;
}

#[tokio::test]
async fn test_acceptance_calendar_ai_task_random_window_end_to_end() {
    use chrono::{DateTime, Duration as ChronoDuration, Utc};
    use engram_core::calendar_ics::{format_utc_rfc3339, render_ics_calendar};
    use engram_core::calendar_scheduler::{run_scheduler_tick, CATCHUP_WINDOW_SECS};
    use engram_core::db::{ConversationDb, NewCalendarEvent, CALENDAR_KIND_AI_TASK};
    use engram_core::opencode::client::InMemoryMockOpenCodeBackend;

    let tmp = tempfile::TempDir::new().unwrap();
    let db = Arc::new(ConversationDb::open(&tmp.path().join("window_e2e.db")).unwrap());
    let state = StateStore::new(false);

    let mut cfg = AppConfig::default();
    cfg.server.host = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.admin_host = "127.0.0.1".into();
    cfg.server.admin_port = 0;
    cfg.server.admin_token = engram_core::config::SecretString::secret("win-tok");
    cfg.opencode.mock_mode = true;

    let mock_backend = InMemoryMockOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(cfg.opencode.clone(), Some(state.clone()), Some(mock_backend));
    opencode.start().await.unwrap();
    let task_mgr = BackgroundTaskManager::new(Arc::clone(&opencode), state.clone(), None).await;
    task_mgr.set_db(Arc::clone(&db));

    let srv = EngramHttpServer::new(cfg.clone(), state.clone());
    srv.set_conversation_db(Arc::clone(&db)).await;
    srv.set_task_manager(Arc::clone(&task_mgr)).await;
    srv.start().await.unwrap();
    let base = format!("http://127.0.0.1:{}", srv.admin_bound_port());
    let http = reqwest::Client::new();

    // 1. HTTP rejects recurring ai_task with window >= recurrence interval (400)
    let base_start = Utc::now() + ChronoDuration::hours(2);
    let bad_resp = http
        .post(format!("{base}/api/calendar/events"))
        .bearer_auth("win-tok")
        .json(&serde_json::json!({
            "kind": "ai_task",
            "title": "Invalid 25h daily window",
            "task_prompt": "Check",
            "start_at": format_utc_rfc3339(&base_start),
            "end_at": format_utc_rfc3339(&(base_start + ChronoDuration::hours(25))),
            "rrule": "FREQ=DAILY",
            "enabled": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // 2. Recurring daily windowed ai_task fires within catch-up of jittered next_run_at,
    //    then advances cleanly to tomorrow's canonical window [day2_start, day2_end]
    let day1_start = Utc::now() + ChronoDuration::minutes(30);
    let day1_end = day1_start + ChronoDuration::hours(3);
    let rec = db
        .create_calendar_event(NewCalendarEvent {
            title: "Daily windowed task".into(),
            start_at: format_utc_rfc3339(&day1_start),
            end_at: Some(format_utc_rfc3339(&day1_end)),
            rrule: Some("FREQ=DAILY".into()),
            kind: CALENDAR_KIND_AI_TASK.into(),
            task_prompt: Some("Daily check".into()),
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let fire1 = DateTime::parse_from_rfc3339(rec.next_run_at.as_deref().unwrap())
        .unwrap()
        .with_timezone(&Utc);
    let day1_start_sec = DateTime::parse_from_rfc3339(&rec.start_at)
        .unwrap()
        .with_timezone(&Utc);
    let day1_end_sec = DateTime::parse_from_rfc3339(rec.end_at.as_deref().unwrap())
        .unwrap()
        .with_timezone(&Utc);
    assert!(fire1 >= day1_start_sec && fire1 <= day1_end_sec);

    // Trigger within 15m catch-up of chosen jittered fire time
    assert_eq!(
        run_scheduler_tick(&db, &task_mgr, fire1 + ChronoDuration::seconds(60)).await,
        1
    );
    let after_fire1 = db.get_calendar_event(&rec.id).await.unwrap().unwrap();
    let fire2 = DateTime::parse_from_rfc3339(after_fire1.next_run_at.as_deref().unwrap())
        .unwrap()
        .with_timezone(&Utc);
    let day2_start = day1_start_sec + ChronoDuration::days(1);
    let day2_end = day2_start + ChronoDuration::hours(3);
    assert!(
        fire2 >= day2_start && fire2 <= day2_end,
        "day2 fire time {fire2} must lie inside canonical [{day2_start}, {day2_end}]"
    );

    // 3. Stale skip (> 900s past jittered fire2) skips day2 without firing and advances to day3 window
    assert_eq!(
        run_scheduler_tick(
            &db,
            &task_mgr,
            fire2 + ChronoDuration::seconds(CATCHUP_WINDOW_SECS + 120)
        )
        .await,
        0
    );
    let after_stale = db.get_calendar_event(&rec.id).await.unwrap().unwrap();
    let fire3 = DateTime::parse_from_rfc3339(after_stale.next_run_at.as_deref().unwrap())
        .unwrap()
        .with_timezone(&Utc);
    let day3_start = day1_start_sec + ChronoDuration::days(2);
    let day3_end = day3_start + ChronoDuration::hours(3);
    assert!(
        fire3 >= day3_start && fire3 <= day3_end,
        "day3 fire time {fire3} must lie inside canonical [{day3_start}, {day3_end}]"
    );

    // 4. ICS export includes DTSTART..DTEND and notes random window in DESCRIPTION
    let ics = render_ics_calendar(&[after_stale], "ENGRAM");
    let unfolded = ics.replace("\r\n ", "");
    assert!(unfolded.contains("DTSTART:"));
    assert!(unfolded.contains("DTEND:"));
    assert!(unfolded.contains("Запуск: в случайное время внутри указанного интервала."));

    task_mgr.stop_all().await;
    opencode.stop().await;
    srv.stop().await;
}
